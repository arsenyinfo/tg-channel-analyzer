use crate::{
    analysis::MessageDict,
    photos::{self, Photo},
};
use sha2::{Digest, Sha256};

pub(crate) struct AnalysisPrompt {
    pub text: String,
    pub photos: Vec<Photo>,
}

impl AnalysisPrompt {
    pub async fn prepare(
        messages: &[MessageDict],
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let sources = messages
            .iter()
            .enumerate()
            .filter_map(|(i, m)| Some((i as i32, m.photo()?.to_owned())))
            .collect();
        let limit = photos::budget(messages.iter().map(|m| {
            (
                m.message.as_deref().unwrap_or_default(),
                m.photo().is_some(),
            )
        }));
        let photos = photos::load(sources, limit).await;
        Ok(Self {
            text: render(messages, &photos)?,
            photos,
        })
    }

    pub fn key(&self, model: &str) -> String {
        let mut h = Sha256::new();
        h.update(model.as_bytes());
        h.update([0]);
        h.update(self.text.as_bytes());
        for p in &self.photos {
            h.update(p.id.to_be_bytes());
            h.update(Sha256::digest(p.jpeg.as_bytes()));
        }
        format!("{:x}", h.finalize())
    }
}

pub fn generate_analysis_prompt(
    messages: &[MessageDict],
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    render(messages, &[])
}

fn render(
    messages: &[MessageDict],
    photos: &[Photo],
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let rows: Vec<_> = messages
        .iter()
        .enumerate()
        .filter_map(|(i, m)| {
            if !m.has_text() && !photos.iter().any(|p| p.id == i as i32) {
                return None;
            }
            Some(serde_json::json!({"id":i,"date":m.date,"message":m.message}))
        })
        .collect();
    if rows.is_empty() {
        return Err("No usable text or photos".into());
    }
    Ok(format!(
        "{}\n<channel_messages>\n{}\n</channel_messages>",
        include_str!("analysis.txt"),
        serde_json::to_string(&rows)?
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn photos_become_evidence_only_after_download() {
        let rows = [MessageDict {
            date: None,
            message: None,
            images: Some(vec!["https://cdn1.telesco.pe/raw".into()]),
        }];
        assert!(render(&rows, &[]).is_err());
        let photos = vec![Photo {
            id: 0,
            jpeg: "abc".into(),
        }];
        let text = render(&rows, &photos).unwrap();
        assert!(!text.contains("telesco.pe"));
        let mut p = AnalysisPrompt { text, photos };
        let key = p.key("primary");
        assert_ne!(key, p.key("fallback"));
        p.photos[0].jpeg = "def".into();
        assert_ne!(key, p.key("primary"));
    }
}
