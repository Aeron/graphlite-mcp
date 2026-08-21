use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use fastembed::{EmbeddingModel, TextEmbedding, TextInitOptions};
use tokio::sync::OnceCell;

use anyhow::{Result, anyhow};

/// Wraps a fastembed model for async callers.
///
/// Loads lazily on first use. Dispatches CPU work through `spawn_blocking` so
/// model initialization and inference do not stall the Tokio reactor.
#[derive(Clone)]
pub struct EmbeddingService {
    model_kind: EmbeddingModel,
    cache_dir: PathBuf,
    cell: Arc<OnceCell<Arc<Mutex<TextEmbedding>>>>,
}

impl EmbeddingService {
    /// Creates a lazy service for `model` and `cache_dir`.
    pub fn new(model: EmbeddingModel, cache_dir: PathBuf) -> Self {
        EmbeddingService {
            model_kind: model,
            cache_dir,
            cell: Arc::new(OnceCell::new()),
        }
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
                            .map_err(|e| anyhow!("embedding: {e}"))
                    })
                    .await
                    .map_err(|e| anyhow!("embedding join: {e}"))?
                }
            })
            .await
            .map(Arc::clone)
    }

    /// Embeds owned strings in one ONNX inference pass.
    pub async fn embed_batch_owned(
        &self,
        texts: Vec<String>,
    ) -> Result<(Vec<String>, Vec<Vec<f32>>)> {
        let expected = texts.len();
        let model = self.model().await?;
        tokio::task::spawn_blocking(move || {
            let mut guard = model.lock().expect("embedding mutex poisoned");
            let embeddings = guard
                .embed(&texts, None)
                .map_err(|e| anyhow!("embedding: {e}"))?;
            if embeddings.len() != expected {
                return Err(anyhow!(
                    "embedding returned {} vectors for {} inputs",
                    embeddings.len(),
                    expected
                ));
            }
            Ok((texts, embeddings))
        })
        .await
        .map_err(|e| anyhow!("embedding join: {e}"))?
    }

    /// Embeds one owned string and returns its raw float vector.
    pub async fn embed_owned(&self, text: String) -> Result<(String, Vec<f32>)> {
        let (mut texts, mut embeddings) = self.embed_batch_owned(vec![text]).await?;
        let text = texts
            .pop()
            .ok_or_else(|| anyhow!("embedding returned no input text"))?;
        let embedding = embeddings
            .pop()
            .ok_or_else(|| anyhow!("embedding returned no vector"))?;
        Ok((text, embedding))
    }
}
