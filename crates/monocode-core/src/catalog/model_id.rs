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

    /// remoteModels.ts `comparable`: how the desktop matches a saved id to
    /// its catalog across id schemes.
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
