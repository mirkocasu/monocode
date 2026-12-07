//! Translate the same validated local images into each transport's wire format.
use super::*;
impl Request {
    pub(super) fn codex_input(&self) -> Value {
        let mut blocks = vec![json!({"type":"text","text":self.prompt})];
        blocks.extend(
            self.turn
                .attachments
                .iter()
                .filter(|p| crate::composer::image_mime(p).is_some())
                .map(|p| json!({"type":"localImage","path":p})),
        );
        json!(blocks)
    }
    /// The user message for Claude Code. Ultrathink is not an effort level
    /// Claude Code takes; the prompt asks for it.
    pub(super) fn claude_content(&self) -> Result<Value, String> {
        let prompt = match self.settings.effort.as_deref() {
            Some("ultrathink") if self.prompt.is_empty() => "Ultrathink:".into(),
            Some("ultrathink") => format!("Ultrathink:\n{}", self.prompt),
            _ => self.prompt.clone(),
        };
        if !self
            .turn
            .attachments
            .iter()
            .any(|p| crate::composer::image_mime(p).is_some())
        {
            return Ok(json!(prompt));
        }
        let mut blocks = vec![json!({"type":"text","text":prompt})];
        for path in &self.turn.attachments {
            if let Some(mime) = crate::composer::image_mime(path) {
                blocks.push(json!({"type":"image","source":{"type":"base64","media_type":mime,"data":crate::composer::image_data(path)?}}));
            }
        }
        Ok(json!(blocks))
    }
    pub(super) fn acp_content(&self) -> Result<Value, String> {
        let mut blocks = vec![json!({"type":"text","text":self.prompt})];
        for path in &self.turn.attachments {
            if let Some(mime) = crate::composer::image_mime(path) {
                blocks.push(json!({"type":"image","mimeType":mime,"data":crate::composer::image_data(path)?}));
            }
        }
        Ok(json!(blocks))
    }
    pub(super) fn pi_images(&self) -> Result<Value, String> {
        let mut blocks = Vec::new();
        for path in &self.turn.attachments {
            if let Some(mime) = crate::composer::image_mime(path) {
                blocks.push(json!({"type":"image","mimeType":mime,"data":crate::composer::image_data(path)?}));
            }
        }
        Ok(json!(blocks))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn images_use_native_transport_blocks_and_text_stays_text() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("image.png");
        std::fs::write(&path, [137, 80, 78, 71]).unwrap();
        let mut request = Request {
            owner: None,
            kind: Kind::Codex,
            binary: "unused".into(),
            cwd: temp.path().into(),
            prompt: "Look at this".into(),
            provider_id: None,
            model: None,
            settings: Default::default(),
            turn: Default::default(),
        };
        assert_eq!(request.claude_content().unwrap(), json!("Look at this"));
        request.turn.attachments.push(path.clone());
        assert_eq!(
            request.codex_input()[1],
            json!({"type":"localImage","path":path})
        );
        assert_eq!(
            request.claude_content().unwrap()[1]["source"]["data"],
            "iVBORw=="
        );
        assert_eq!(request.acp_content().unwrap()[1]["mimeType"], "image/png");
        assert_eq!(request.pi_images().unwrap()[0]["type"], "image");
    }
    #[test]
    fn image_named_folders_are_not_sent_as_images() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("screenshots.png");
        std::fs::create_dir(&folder).unwrap();
        let mut request = Request {
            owner: None,
            kind: Kind::Claude,
            binary: "unused".into(),
            cwd: temp.path().into(),
            prompt: "Look at this".into(),
            provider_id: None,
            model: None,
            settings: Default::default(),
            turn: Default::default(),
        };
        request.turn.attachments.push(folder);
        assert_eq!(request.codex_input().as_array().unwrap().len(), 1);
        assert_eq!(request.claude_content().unwrap(), json!("Look at this"));
        assert_eq!(request.acp_content().unwrap().as_array().unwrap().len(), 1);
        assert_eq!(request.pi_images().unwrap(), json!([]));
    }
}
