//! What the app knows about each Inbox provider's connection. The Inbox view
//! feeds it after every fetch, and Settings and the automation trigger menu
//! read it, so neither depends on the view's items, filters or visibility.
use gpui::{Context, EventEmitter};
use monocode_core::inbox::{Provider, Snapshot, Status};
use std::collections::{BTreeMap, HashMap};

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Connection {
    pub connected: bool,
    /// Where it is connected to, or why it is not.
    pub description: String,
}

/// The connections changed: nothing else the Inbox does is announced here.
pub(crate) struct Changed;

#[derive(Default)]
pub(crate) struct InboxService {
    connections: BTreeMap<Provider, Connection>,
}

impl EventEmitter<Changed> for InboxService {}

fn describe(status: &Status, error: Option<&String>) -> String {
    if let Some(error) = error {
        error.clone()
    } else if !status.connected {
        "Not connected".into()
    } else if !status.site.is_empty() {
        status.site.clone()
    } else if !status.url.is_empty() {
        status.url.clone()
    } else if !status.organization.is_empty() {
        status.organization.clone()
    } else {
        "Connected".into()
    }
}

impl InboxService {
    /// What Settings shows for each provider: whether it is connected and a
    /// line saying where, or why it failed.
    pub(crate) fn statuses(&self) -> HashMap<Provider, (bool, String)> {
        self.connections
            .iter()
            .map(|(provider, connection)| {
                (
                    *provider,
                    (connection.connected, connection.description.clone()),
                )
            })
            .collect()
    }

    /// Which providers can feed an event automation.
    pub(crate) fn connected(&self) -> HashMap<Provider, bool> {
        self.connections
            .iter()
            .map(|(provider, connection)| (*provider, connection.connected))
            .collect()
    }

    /// The connections a fetch found, with the errors of the providers that
    /// did not answer.
    pub(crate) fn record(&mut self, snapshot: &Snapshot, cx: &mut Context<Self>) {
        let mut connections = snapshot
            .connections
            .iter()
            .map(|(provider, status)| {
                (
                    *provider,
                    Connection {
                        connected: status.connected,
                        description: describe(status, snapshot.errors.get(provider)),
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();
        for (provider, error) in &snapshot.errors {
            connections.entry(*provider).or_insert_with(|| Connection {
                connected: false,
                description: error.clone(),
            });
        }
        self.replace(connections, cx);
    }

    /// A provider connected or disconnected from its dialog.
    pub(crate) fn set(&mut self, provider: Provider, status: &Status, cx: &mut Context<Self>) {
        let mut connections = self.connections.clone();
        connections.insert(
            provider,
            Connection {
                connected: status.connected,
                description: describe(status, None),
            },
        );
        self.replace(connections, cx);
    }

    fn replace(&mut self, connections: BTreeMap<Provider, Connection>, cx: &mut Context<Self>) {
        if self.connections != connections {
            self.connections = connections;
            cx.emit(Changed);
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{AppContext as _, TestAppContext};

    fn snapshot(connected: &[Provider]) -> Snapshot {
        Snapshot {
            connections: connected
                .iter()
                .map(|provider| {
                    (
                        *provider,
                        Status {
                            connected: true,
                            ..Status::default()
                        },
                    )
                })
                .collect(),
            ..Snapshot::default()
        }
    }

    #[gpui::test]
    fn only_a_change_of_connection_is_announced(cx: &mut TestAppContext) {
        let service = cx.new(|_| InboxService::default());
        let announced = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = announced.clone();
        let _subscription = cx.update(|cx| {
            cx.subscribe(&service, move |_, _: &Changed, _| {
                count.set(count.get() + 1)
            })
        });

        let fetched = snapshot(&[Provider::GitHub]);
        service.update(cx, |service, cx| service.record(&fetched, cx));
        service.update(cx, |service, cx| service.record(&fetched, cx));
        assert_eq!(announced.get(), 1, "the same answer again says nothing");

        let mut failing = snapshot(&[Provider::GitHub]);
        failing
            .errors
            .insert(Provider::Linear, "Linear API key is invalid".into());
        service.update(cx, |service, cx| service.record(&failing, cx));
        assert_eq!(announced.get(), 2);
        service.read_with(cx, |service, _| {
            let statuses = service.statuses();
            assert_eq!(statuses[&Provider::GitHub], (true, "Connected".into()));
            assert_eq!(
                statuses[&Provider::Linear],
                (false, "Linear API key is invalid".into())
            );
            assert!(service.connected()[&Provider::GitHub]);
        });
    }

    #[gpui::test]
    fn a_dialog_result_updates_one_provider(cx: &mut TestAppContext) {
        let service = cx.new(|_| InboxService::default());
        let status = Status {
            connected: true,
            site: "https://acme.atlassian.net".into(),
            ..Status::default()
        };
        service.update(cx, |service, cx| service.set(Provider::Jira, &status, cx));
        service.read_with(cx, |service, _| {
            assert_eq!(
                service.statuses()[&Provider::Jira],
                (true, "https://acme.atlassian.net".into())
            );
        });
    }
}
