//! A model has two spellings: the desktop database's `harness:model`, which
//! may carry a bracketed variant, and the id the provider's CLI takes. Both
//! directions live here so a naming rule changes in one place.

/// The id the provider's CLI takes for a desktop model id; `None` when the
/// desktop leaves the choice to the provider.
pub fn native_model(model: &str, provider: &str) -> Option<String> {
    let model = model.trim();
    let model = model.strip_prefix(&format!("{provider}:")).unwrap_or(model);
    let model = model.split('[').next().unwrap_or(model);
    if model.is_empty() || model == "default" {
        return None;
    }
    let model = if provider == "claude"
        && !model.starts_with("claude-")
        && model.chars().any(|c| c.is_ascii_digit())
    {
        format!("claude-{}", model.replace('.', "-"))
    } else {
        model.into()
    };
    Some(model)
}

/// The desktop id for a native model. The desktop's live Claude list drops
/// the `claude-` prefix and matches dotted and dashed versions alike, so the
/// dashed native version is written as it is.
pub fn desktop_model(model: Option<&str>, provider: &str) -> String {
    let model = model.unwrap_or("default");
    let model = if provider == "claude" {
        model.strip_prefix("claude-").unwrap_or(model)
    } else {
        model
    };
    format!("{provider}:{model}")
}

/// Whether two spellings name the same model of a provider, across the
/// provider-qualified, `claude-` prefixed, dotted, `[1m]` and Antigravity
/// effort-suffixed forms.
pub fn same_model(provider: &str, left: &str, right: &str) -> bool {
    let normalize = |id: &str| {
        let id = id.strip_prefix(&format!("{provider}:")).unwrap_or(id);
        let id = id.strip_suffix("[1m]").unwrap_or(id);
        if provider == "claude" {
            id.strip_prefix("claude-")
                .unwrap_or(id)
                .replace('.', "-")
                .to_lowercase()
        } else if provider == "antigravity" {
            normalize_antigravity_id(id)
        } else {
            id.to_lowercase()
        }
    };
    normalize(left) == normalize(right)
}

fn normalize_antigravity_id(id: &str) -> String {
    let lower = id.to_lowercase();
    let Some(rest) = lower.strip_prefix("gemini-") else {
        return lower;
    };
    let parts: Vec<&str> = rest.split('-').filter(|p| !p.is_empty()).collect();
    let is_version = |part: &str| {
        part.len() != 8
            && part
                .split('.')
                .all(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
    };
    let version_len = parts.iter().take_while(|part| is_version(part)).count();
    if version_len == 0 || version_len >= parts.len() {
        return lower;
    }
    let tail = &parts[version_len..];
    let family_slice = if tail.len() > 1
        && matches!(
            *tail.last().unwrap(),
            "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
        ) {
        &tail[..tail.len() - 1]
    } else {
        tail
    };
    let family: Vec<&str> = family_slice
        .iter()
        .copied()
        .filter(|part| *part != "tiered")
        .collect();
    if family.is_empty() {
        return lower;
    }
    format!(
        "gemini-{}-{}",
        parts[..version_len].join("."),
        family.join("-")
    )
}

/// The id the phone and the desktop app use, which keeps the dotted spelling
/// their saved choices have for the four Claude models that predate the
/// dashed ids.
pub fn phone_model(model: Option<&str>, provider: &str) -> String {
    let legacy = match (provider, model) {
        ("claude", Some("claude-opus-4-6")) => Some("opus-4.6"),
        ("claude", Some("claude-sonnet-4-6")) => Some("sonnet-4.6"),
        ("claude", Some("claude-opus-4-5")) => Some("opus-4.5"),
        ("claude", Some("claude-haiku-4-5")) => Some("haiku-4.5"),
        _ => None,
    };
    legacy.map_or_else(
        || desktop_model(model, provider),
        |id| format!("{provider}:{id}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::Kind;

    #[test]
    fn model_picker_keys_are_translated_to_provider_model_ids() {
        assert_eq!(
            native_model("codex:gpt-6.1-sol", "codex").as_deref(),
            Some("gpt-6.1-sol")
        );
        assert_eq!(
            native_model("claude:opus-4.8[effort=high]", "claude").as_deref(),
            Some("claude-opus-4-8")
        );
        assert_eq!(
            native_model("claude:sonnet", "claude").as_deref(),
            Some("sonnet")
        );
        assert_eq!(
            native_model("opencode:provider/model", "opencode").as_deref(),
            Some("provider/model")
        );
        assert_eq!(native_model("codex:default", "codex"), None);
    }

    #[test]
    fn saved_model_ids_compare_across_claude_context_and_catalog_formats() {
        assert!(same_model("claude", "claude:opus-5.5", "claude-opus-5-5"));
        assert!(same_model("claude", "claude-fable-5[1m]", "claude-fable-5"));
        assert!(!same_model("claude", "opus", "claude-opus-5-5"));
        assert!(!same_model("codex", "same-5.5", "same-5-5"));
        assert!(same_model(
            "antigravity",
            "gemini-4-neon-medium",
            "gemini-4-neon"
        ));
        assert!(same_model(
            "antigravity",
            "antigravity:gemini-4-hydrogen-tiered-xhigh",
            "gemini-4-hydrogen"
        ));
        assert!(same_model(
            "antigravity",
            "gemini-3-8-flash",
            "gemini-3.8-flash"
        ));
        assert!(!same_model(
            "antigravity",
            "gemini-4-neon-medium",
            "gemini-4-carbon-medium"
        ));
        assert!(!same_model(
            "antigravity",
            "gemini-pro-orchestrator-neon",
            "gemini-pro-orchestrator-argon"
        ));
    }

    #[test]
    fn the_phone_keeps_dotted_ids_for_the_older_claude_models_only() {
        for (native, wire) in [
            ("claude-opus-4-6", "claude:opus-4.6"),
            ("claude-haiku-4-5", "claude:haiku-4.5"),
            ("claude-opus-5-5", "claude:opus-5-5"),
            ("sonnet", "claude:sonnet"),
        ] {
            assert_eq!(phone_model(Some(native), "claude"), wire);
            assert_eq!(native_model(wire, "claude").as_deref(), Some(native));
        }
        assert_eq!(phone_model(None, "codex"), "codex:default");
        assert_eq!(
            phone_model(Some("claude-opus-4-6"), "opencode"),
            "opencode:claude-opus-4-6"
        );
    }

    #[test]
    fn a_native_id_survives_the_desktop_spelling_for_every_provider() {
        for kind in Kind::ALL {
            let natives: &[&str] = if kind == Kind::Claude {
                &["sonnet", "claude-opus-4-8", "claude-opus-5-20260101"]
            } else {
                &[
                    "gpt-6.1-sol",
                    "claude-opus-4-8",
                    "provider/model-1.5",
                    "route:vendor/model",
                ]
            };
            for native in natives {
                let desktop = desktop_model(Some(native), kind.id());
                assert!(desktop.starts_with(&format!("{}:", kind.id())));
                assert_eq!(
                    native_model(&desktop, kind.id()).as_deref(),
                    Some(*native),
                    "{} {native}",
                    kind.id()
                );
            }
            let default = desktop_model(None, kind.id());
            assert_eq!(native_model(&default, kind.id()), None);
        }
    }

    /// How the desktop app matches a saved id to its catalog across id
    /// schemes.
    fn desktop_comparable(id: &str) -> String {
        let id = id.split_once(':').map_or(id, |(_, model)| model);
        let id = id.to_lowercase();
        let id = id.strip_suffix("[1m]").unwrap_or(&id);
        id.strip_prefix("claude-").unwrap_or(id).replace('.', "-")
    }

    #[test]
    fn the_desktop_recognises_every_built_in_model_written_back() {
        let source = include_str!("../../../../src/features/sessions/model/models.ts");
        let ids = regex::Regex::new(r#"id: "([a-z]+):([^"]+)""#).unwrap();
        let mut checked = 0;
        for found in ids.captures_iter(source) {
            let provider = &found[1];
            let desktop = &format!("{provider}:{}", &found[2]);
            if Kind::parse(provider).is_none() {
                continue;
            }
            let Some(native) = native_model(desktop, provider) else {
                continue;
            };
            let written = desktop_model(Some(&native), provider);
            assert_eq!(
                desktop_comparable(&written),
                desktop_comparable(desktop),
                "{desktop} came back as {written}"
            );
            checked += 1;
        }
        assert!(checked > 8, "models.ts no longer lists built-in ids");
    }
}
