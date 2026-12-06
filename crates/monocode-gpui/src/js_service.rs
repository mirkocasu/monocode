//! Embedded JavaScript for the editor and the arcade. Bundles are large, so a
//! runtime evaluates its bundle once and serves many calls.
//!
//! The editor's bundles run on lanes: one worker thread per bundle that owns
//! the runtime, so callers on the background executor share it instead of
//! each building their own. A lane drops its runtime after a quiet spell and
//! after any failed call, and builds it again on the next call. A call's time
//! budget counts the lane thread's CPU time, so a busy machine does not cut a
//! long analysis short. The arcade's engine is cheap and keeps its state in
//! the script, so it lives on the UI thread that drives it.
//!
//! Visuals have their own sandbox in `monocode_core::visual`; the views that
//! host them share the pool in `crate::visuals::pool`.
use monocode_core::util::clock::thread_cpu_time;
use rquickjs::{Context, Ctx, Runtime};
use std::{
    cell::Cell,
    panic::AssertUnwindSafe,
    rc::Rc,
    sync::{
        OnceLock,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};

/// What a lane's runtime does with one call, run with the bundle loaded.
type Job = Box<dyn for<'js> FnOnce(Ctx<'js>) -> rquickjs::Result<String> + Send>;

const EDITOR_MEMORY: usize = 256 * 1024 * 1024;
const ANALYSIS_MEMORY: usize = 64 * 1024 * 1024;
const STOPPED: &str = "The JavaScript service stopped";
const IDLE: Duration = Duration::from_secs(60);

struct Request {
    job: Job,
    time: Duration,
    reply: mpsc::Sender<Result<String, String>>,
}

/// Search, completions, hunk actions and Emmet.
pub(crate) static EDITOR: Lane = Lane::new(
    include_str!("../assets/native-editor.js"),
    EDITOR_MEMORY,
    4 * 1024 * 1024,
);
/// Parsing for the languages without a Tree-sitter grammar. It can run for
/// seconds on a large file, so it has a lane that search never waits behind.
pub(crate) static ANALYSIS: Lane = Lane::new(
    include_str!("../assets/native-editor.js"),
    ANALYSIS_MEMORY,
    2 * 1024 * 1024,
);
pub(crate) static FORMAT: Lane = Lane::new(
    include_str!("../assets/native-format.js"),
    EDITOR_MEMORY,
    4 * 1024 * 1024,
);

pub(crate) struct Lane {
    bundle: &'static str,
    memory: usize,
    stack: usize,
    sender: OnceLock<mpsc::Sender<Request>>,
    loads: AtomicUsize,
}

impl Lane {
    const fn new(bundle: &'static str, memory: usize, stack: usize) -> Self {
        Self {
            bundle,
            memory,
            stack,
            sender: OnceLock::new(),
            loads: AtomicUsize::new(0),
        }
    }

    /// Runs `job` on the lane's runtime and waits for its answer. `time` is
    /// the budget for the call; loading the bundle, when the lane has to,
    /// gets a budget of the same size before it.
    pub(crate) fn call(
        &'static self,
        time: Duration,
        job: impl for<'js> FnOnce(Ctx<'js>) -> rquickjs::Result<String> + Send + 'static,
    ) -> Result<String, String> {
        let sender = self.sender.get_or_init(|| self.start());
        let (reply, answer) = mpsc::channel();
        sender
            .send(Request {
                job: Box::new(job),
                time,
                reply,
            })
            .map_err(|_| STOPPED.to_owned())?;
        answer.recv().map_err(|_| STOPPED.to_owned())?
    }

    /// How many times the bundle has been evaluated.
    #[cfg(test)]
    pub(crate) fn loads(&self) -> usize {
        self.loads.load(Ordering::Relaxed)
    }

    fn start(&'static self) -> mpsc::Sender<Request> {
        let (sender, requests) = mpsc::channel::<Request>();
        std::thread::Builder::new()
            .name("js-service".into())
            // QuickJS is allowed `stack` bytes of recursion; the thread needs room for that.
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                let mut slot = Slot::new(self);
                loop {
                    let request = if slot.loaded.is_some() {
                        match requests.recv_timeout(IDLE) {
                            Ok(request) => request,
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                slot.release();
                                continue;
                            }
                            Err(mpsc::RecvTimeoutError::Disconnected) => return,
                        }
                    } else {
                        match requests.recv() {
                            Ok(request) => request,
                            Err(_) => return,
                        }
                    };
                    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
                        slot.run(request.time, request.job)
                    }))
                    .unwrap_or_else(|_| {
                        slot.release();
                        Err("The JavaScript call panicked".into())
                    });
                    let _ = request.reply.send(result);
                }
            })
            .expect("the JavaScript service thread");
        sender
    }
}

/// A lane's runtime, once its bundle is evaluated. The context goes first so
/// it is dropped before the runtime it lives in.
struct Loaded {
    context: Context,
    _runtime: Runtime,
    budget: Rc<Budget>,
}

/// The CPU time the runtime's current load or call may still use, checked by
/// its interrupt handler.
#[derive(Default)]
struct Budget {
    deadline: Cell<Duration>,
    ran_out: Cell<bool>,
}

impl Budget {
    fn start(&self, time: Duration) {
        self.deadline.set(thread_cpu_time() + time);
        self.ran_out.set(false);
    }

    fn expired(&self) -> bool {
        let expired = thread_cpu_time() >= self.deadline.get();
        if expired {
            self.ran_out.set(true);
        }
        expired
    }

    /// An interrupt inside a promise job leaves the promise pending, which
    /// rquickjs reports as a dead lock; the budget knows the real reason.
    fn explain(&self, error: rquickjs::Error, time: Duration) -> String {
        if self.ran_out.get() {
            format!("The JavaScript call ran past its {time:?} time budget")
        } else {
            error.to_string()
        }
    }
}

struct Slot {
    lane: &'static Lane,
    loaded: Option<Loaded>,
}

impl Slot {
    fn new(lane: &'static Lane) -> Self {
        Self { lane, loaded: None }
    }

    fn load(&self, time: Duration) -> Result<Loaded, String> {
        let runtime = Runtime::new().map_err(|e| e.to_string())?;
        runtime.set_memory_limit(self.lane.memory);
        runtime.set_max_stack_size(self.lane.stack);
        let budget = Rc::new(Budget::default());
        budget.start(time);
        let limit = budget.clone();
        runtime.set_interrupt_handler(Some(Box::new(move || limit.expired())));
        let context = Context::full(&runtime).map_err(|e| e.to_string())?;
        context
            .with(|ctx| ctx.eval::<(), _>(self.lane.bundle))
            .map_err(|e| budget.explain(e, time))?;
        self.lane.loads.fetch_add(1, Ordering::Relaxed);
        Ok(Loaded {
            context,
            _runtime: runtime,
            budget,
        })
    }

    /// A failed call may have left the interpreter half-way through
    /// something, so the next call starts from a fresh one.
    fn run(&mut self, time: Duration, job: Job) -> Result<String, String> {
        let loaded = match self.loaded.take() {
            Some(loaded) => loaded,
            None => self.load(time)?,
        };
        loaded.budget.start(time);
        let result = loaded
            .context
            .with(job)
            .map_err(|e| loaded.budget.explain(e, time));
        if result.is_ok() {
            self.loaded = Some(loaded);
        }
        result
    }

    fn release(&mut self) {
        self.loaded = None;
    }
}

/// A script on the thread that drives it, with its bundle evaluated once.
struct Script {
    context: Context,
    _runtime: Runtime,
}

impl Script {
    fn load(bundle: &str, memory: usize) -> Result<Self, String> {
        let runtime = Runtime::new().map_err(|e| e.to_string())?;
        runtime.set_memory_limit(memory);
        let context = Context::full(&runtime).map_err(|e| e.to_string())?;
        context
            .with(|ctx| ctx.eval::<(), _>(bundle))
            .map_err(|e| e.to_string())?;
        Ok(Self {
            context,
            _runtime: runtime,
        })
    }

    fn call(
        &self,
        function: &str,
        args: impl for<'js> rquickjs::function::IntoArgs<'js>,
    ) -> Result<String, String> {
        self.context
            .with(|ctx| {
                let engine: rquickjs::Object = ctx.globals().get("NativeArcade")?;
                let function: rquickjs::Function = engine.get(function)?;
                function.call::<_, String>(args)
            })
            .map_err(|e| e.to_string())
    }
}

/// The settings arcade's script. Its Pac-man and Snake boards and the
/// composer runner's physics are two entry points of one bundle, and each
/// engine keeps its state in the script, so every user builds its own.
pub(crate) struct ArcadeEngine(Script);

/// One step of a board, in the order the script takes them.
pub(crate) struct BoardStep<'a> {
    pub cols: usize,
    pub rows: usize,
    pub dt: f32,
    pub playing: bool,
    pub game: usize,
    pub mode: &'a str,
    pub heading: (i32, i32),
}

/// One step of the composer runner.
pub(crate) struct RunnerStep<'a> {
    pub at_ms: f64,
    pub width: f32,
    pub busy: bool,
    pub obstacle: Option<serde_json::Value>,
    pub reduced: bool,
    pub mascot: &'a str,
}

impl ArcadeEngine {
    pub(crate) fn new() -> Result<Self, String> {
        Script::load(
            include_str!("../assets/settings-arcade.js"),
            8 * 1024 * 1024,
        )
        .map(Self)
    }

    /// The board as JSON: lit cells, sprites, pickup, bubble and the score.
    pub(crate) fn board(&self, step: BoardStep) -> Result<String, String> {
        self.0.call(
            "frame",
            (
                step.cols,
                step.rows,
                step.dt,
                step.playing,
                step.game,
                step.mode,
                vec![step.heading.0, step.heading.1],
            ),
        )
    }

    /// The runner as JSON: its pose, rows, and the coins and stars around it.
    pub(crate) fn runner(&self, step: RunnerStep) -> Result<String, String> {
        self.0.call(
            "runnerFrame",
            (
                step.at_ms,
                step.width,
                step.busy,
                step.obstacle
                    .map_or_else(|| "null".to_owned(), |o| o.to_string()),
                step.reduced,
                step.mascot,
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    const BUNDLE: &str = "globalThis.calls = 0; globalThis.next = () => String(++calls);";
    const BUDGET: Duration = Duration::from_secs(3);

    fn lane() -> &'static Lane {
        lane_with(BUNDLE)
    }
    fn lane_with(bundle: &'static str) -> &'static Lane {
        Box::leak(Box::new(Lane::new(bundle, 16 * 1024 * 1024, 256 * 1024)))
    }
    fn next(ctx: Ctx<'_>) -> rquickjs::Result<String> {
        let function: rquickjs::Function = ctx.globals().get("next")?;
        function.call(())
    }

    #[test]
    fn calls_share_one_runtime_and_evaluate_the_bundle_once() {
        let lane = lane();
        let answers: Vec<String> = (0..3).map(|_| lane.call(BUDGET, next).unwrap()).collect();
        assert_eq!(answers, ["1", "2", "3"]);
        assert_eq!(lane.loads(), 1);
    }

    #[test]
    fn callers_on_other_threads_use_the_same_runtime() {
        let lane = lane();
        let workers: Vec<_> = (0..4)
            .map(|_| std::thread::spawn(move || lane.call(BUDGET, next).unwrap()))
            .collect();
        let mut answers: Vec<String> = workers.into_iter().map(|w| w.join().unwrap()).collect();
        answers.sort();
        assert_eq!(answers, ["1", "2", "3", "4"]);
        assert_eq!(lane.loads(), 1);
    }

    #[test]
    fn a_failed_call_is_followed_by_a_fresh_runtime() {
        let lane = lane();
        assert_eq!(lane.call(BUDGET, next).unwrap(), "1");
        assert!(
            lane.call(BUDGET, |ctx| ctx.eval::<String, _>("throw new Error('x')"))
                .is_err()
        );
        assert_eq!(lane.call(BUDGET, next).unwrap(), "1");
        assert_eq!(lane.loads(), 2);
    }

    #[test]
    fn a_runaway_call_is_interrupted_and_the_lane_keeps_serving() {
        let lane = lane();
        let started = Instant::now();
        let error = lane
            .call(Duration::from_millis(50), |ctx| {
                ctx.eval::<String, _>("while (true) {}")
            })
            .unwrap_err();
        assert!(!error.is_empty());
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(lane.call(BUDGET, next).unwrap(), "1");
    }

    #[test]
    fn a_call_cut_short_inside_a_promise_says_it_ran_out_of_time() {
        let lane = lane();
        let error = lane
            .call(Duration::from_millis(50), |ctx| {
                ctx.eval::<rquickjs::Promise, _>("(async () => { await null; while (true) {} })()")?
                    .finish()
            })
            .unwrap_err();
        assert!(error.contains("time budget"), "{error}");
        assert_eq!(lane.call(BUDGET, next).unwrap(), "1");
    }

    #[test]
    fn time_the_lane_spends_off_the_cpu_is_not_charged_to_the_call() {
        let lane = lane();
        let answer = lane.call(Duration::from_millis(50), |ctx| {
            std::thread::sleep(Duration::from_millis(200));
            ctx.eval::<String, _>(
                "(() => { let n = 0; for (let i = 0; i < 100000; i++) n += i; return String(n); })()",
            )
        });
        assert_eq!(answer.unwrap(), "4999950000");
    }

    #[test]
    fn loading_the_bundle_leaves_the_first_call_its_whole_budget() {
        let lane = lane_with(
            "const spin = (ms) => { const until = Date.now() + ms; while (Date.now() < until) {} };
             spin(150);
             globalThis.work = () => { spin(150); return 'done'; };",
        );
        let answer = lane.call(Duration::from_millis(250), |ctx| {
            let work: rquickjs::Function = ctx.globals().get("work")?;
            work.call(())
        });
        assert_eq!(answer.unwrap(), "done");
        assert_eq!(lane.loads(), 1);
    }

    #[test]
    fn an_idle_lane_gives_up_its_runtime_and_loads_again_when_asked() {
        let lane = lane();
        let mut slot = Slot::new(lane);
        let job = || -> Job { Box::new(next) };
        assert_eq!(slot.run(BUDGET, job()).unwrap(), "1");
        assert_eq!(slot.run(BUDGET, job()).unwrap(), "2");
        slot.release();
        assert!(slot.loaded.is_none());
        assert_eq!(slot.run(BUDGET, job()).unwrap(), "1");
        assert_eq!(lane.loads(), 2);
    }

    #[test]
    fn the_arcade_script_steps_the_board_and_the_runner() {
        let engine = ArcadeEngine::new().unwrap();
        let board = engine
            .board(BoardStep {
                cols: 40,
                rows: 20,
                dt: 33.,
                playing: false,
                game: 0,
                mode: "mid",
                heading: (0, 0),
            })
            .unwrap();
        assert!(serde_json::from_str::<serde_json::Value>(&board).unwrap()["cells"].is_array());
        let runner = engine
            .runner(RunnerStep {
                at_ms: 33.,
                width: 400.,
                busy: true,
                obstacle: None,
                reduced: false,
                mascot: "invader",
            })
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&runner).unwrap()["active"],
            true
        );
    }
}
