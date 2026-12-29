//! The pictures of a task, as blocks of its first prompt.

use super::*;

impl Session<'_> {
    pub(super) async fn take_pictures(&self) -> Result<Vec<Value>> {
        let wanted = &self.job.options.images;
        if wanted.is_empty() {
            return Ok(Vec::new());
        }
        if self.capabilities["promptCapabilities"]["image"] != true {
            return Err(self.job.error(format!("agent '{}' cannot look at pictures", self.job.task.agent.id)));
        }
        let mut blocks = Vec::new();
        for image in wanted {
            let data = images::load(&*self.desk.values, image).await.map_err(|e| self.job.error(e))?;
            blocks.push(json!({ "type": "image", "mimeType": image.mime, "data": data }));
        }
        Ok(blocks)
    }
}
