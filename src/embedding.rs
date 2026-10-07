use std::{
    num::NonZeroUsize,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use fastembed::{EmbeddingModel as FastEmbeddingModel, TextEmbedding, TextInitOptions};
use tokio::sync::OnceCell;

use anyhow::{Context, Result, anyhow};

use crate::config::EmbeddingModel;

/// Wraps a fastembed model for async callers.
///
/// Loads lazily on first use. Dispatches CPU work through `spawn_blocking` so
/// model initialization and inference do not stall the Tokio reactor.
#[derive(Clone)]
pub struct EmbeddingService {
    model_kind: FastEmbeddingModel,
    cache_dir: PathBuf,
    batch_size: usize,
    cell: Arc<OnceCell<Arc<Mutex<TextEmbedding>>>>,
}

impl EmbeddingService {
    /// Creates a lazy service with a model-aware batch cap.
    pub fn new(model: EmbeddingModel, cache_dir: PathBuf, max_batch_size: NonZeroUsize) -> Self {
        EmbeddingService {
            model_kind: model.into(),
            cache_dir,
            batch_size: model.max_batch_size().min(max_batch_size.get()),
            cell: Arc::new(OnceCell::new()),
        }
    }

    /// Returns the effective inference batch size.
    pub const fn batch_size(&self) -> usize {
        self.batch_size
    }

    /// Returns the shared model, loading it on first use.
    async fn model(&self) -> Result<Arc<Mutex<TextEmbedding>>> {
        self.cell
            .get_or_try_init(|| {
                let model_kind = self.model_kind.clone();
                let cache_dir = self.cache_dir.clone();
                async move {
                    tokio::task::spawn_blocking(move || {
                        tracing::info!(
                            "loading embedding model {:?} (cache: {:?})",
                            model_kind,
                            cache_dir
                        );
                        let opts = TextInitOptions::new(model_kind)
                            .with_cache_dir(cache_dir)
                            .with_show_download_progress(false);
                        TextEmbedding::try_new(opts)
                            .map(|m| Arc::new(Mutex::new(m)))
                            .context("embedding model initialization failed")
                    })
                    .await
                    .context("embedding initialization task failed")?
                }
            })
            .await
            .map(Arc::clone)
    }

    /// Embeds owned strings through one batched FastEmbed call.
    pub async fn embed_batch_owned(&self, texts: Vec<String>) -> Result<Vec<Vec<f32>>> {
        let expected = texts.len();
        let batch_size = self.batch_size;
        let model = self.model().await?;
        tokio::task::spawn_blocking(move || {
            let mut guard = model.lock().expect("embedding mutex poisoned");
            let embeddings = guard
                .embed(&texts, Some(batch_size))
                .context("embedding inference failed")?;
            if embeddings.len() != expected {
                return Err(anyhow!(
                    "embedding returned {} vectors for {} inputs",
                    embeddings.len(),
                    expected
                ));
            }
            Ok(embeddings)
        })
        .await
        .context("embedding inference task failed")?
    }

    /// Embeds one owned string and returns its raw float vector.
    pub async fn embed_owned(&self, text: String) -> Result<Vec<f32>> {
        self.embed_batch_owned(vec![text])
            .await?
            .pop()
            .ok_or_else(|| anyhow!("embedding returned no vector"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_batch_size_uses_model_tier() {
        let service = EmbeddingService::new(
            EmbeddingModel::M3,
            PathBuf::new(),
            NonZeroUsize::new(128).unwrap(),
        );
        assert_eq!(service.batch_size(), 8);
    }

    #[test]
    fn effective_batch_size_uses_user_cap() {
        let service = EmbeddingService::new(
            EmbeddingModel::Small,
            PathBuf::new(),
            NonZeroUsize::new(16).unwrap(),
        );
        assert_eq!(service.batch_size(), 16);
    }
}
