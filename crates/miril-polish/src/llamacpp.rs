//! LlamaCpp backend — local GGUF model inference via `llama-cpp-2`.
//!
//! This module is only available when the `llama-cpp` feature is enabled.

use std::path::{Path, PathBuf};

use llama_cpp_2::context::params::LlamaContextParams;
use llama_cpp_2::llama_backend::LlamaBackend as LlamaLib;
use llama_cpp_2::llama_batch::LlamaBatch;
use llama_cpp_2::model::LlamaModel;
use llama_cpp_2::model::params::LlamaModelParams;
use llama_cpp_2::sampling::LlamaSampler;
use llama_cpp_2::token::data_array::LlamaTokenDataArray;
use miril_core::MirilError;

use crate::prompt::build_prompt;
use crate::{PolishBackend, PolishContext};

/// Maximum number of tokens to generate in the polish response.
const MAX_GENERATION_TOKENS: usize = 2048;

/// Local llama.cpp-based polish backend.
///
/// Loads a GGUF model file and runs inference to clean up transcription text.
pub struct LlamaCppBackend {
    model: LlamaModel,
    backend: LlamaLib,
    model_path: PathBuf,
    n_ctx: u32,
    n_gpu_layers: u32,
}

impl LlamaCppBackend {
    /// Create a new LlamaCpp backend from a GGUF model file path.
    ///
    /// # Arguments
    /// * `model_path` - Path to the .gguf model file
    /// * `n_gpu_layers` - Number of layers to offload to GPU (0 for CPU-only)
    pub fn new(model_path: impl AsRef<Path>, n_gpu_layers: u32) -> Result<Self, MirilError> {
        let model_path = model_path.as_ref().to_path_buf();

        if !model_path.exists() {
            return Err(MirilError::Polish(format!(
                "model file not found: {}",
                model_path.display()
            )));
        }

        let backend = LlamaLib::init().map_err(|e| {
            MirilError::Polish(format!("failed to initialize llama.cpp backend: {e}"))
        })?;

        let model_params = LlamaModelParams::default().with_n_gpu_layers(n_gpu_layers);

        let model =
            LlamaModel::load_from_file(&backend, &model_path, &model_params).map_err(|e| {
                MirilError::Polish(format!(
                    "failed to load model '{}': {e}",
                    model_path.display()
                ))
            })?;

        tracing::info!(
            "loaded llama.cpp model: {} (gpu_layers={})",
            model_path.display(),
            n_gpu_layers
        );

        Ok(Self {
            model,
            backend,
            model_path,
            n_ctx: 4096,
            n_gpu_layers,
        })
    }

    /// Set the context window size (default: 4096).
    pub fn with_context_size(mut self, n_ctx: u32) -> Self {
        self.n_ctx = n_ctx;
        self
    }

    /// Run inference on the given prompt and return the generated text.
    fn generate(&self, prompt: &str) -> Result<String, MirilError> {
        let ctx_params =
            LlamaContextParams::default().with_n_ctx(std::num::NonZero::new(self.n_ctx));

        let mut ctx = self
            .model
            .new_context(&self.backend, ctx_params)
            .map_err(|e| MirilError::Polish(format!("failed to create inference context: {e}")))?;

        // Tokenize the prompt.
        let tokens = self
            .model
            .str_to_token(prompt, llama_cpp_2::model::AddBos::Always)
            .map_err(|e| MirilError::Polish(format!("tokenization failed: {e}")))?;

        if tokens.len() >= self.n_ctx as usize {
            return Err(MirilError::Polish(format!(
                "prompt too long: {} tokens exceeds context window of {}",
                tokens.len(),
                self.n_ctx
            )));
        }

        // Create a batch and fill it with the prompt tokens.
        let mut batch = LlamaBatch::new(self.n_ctx as usize, 1);

        let last_idx = tokens.len() as i32 - 1;
        for (i, &token) in tokens.iter().enumerate() {
            let is_last = i as i32 == last_idx;
            batch
                .add(token, i as i32, &[0], is_last)
                .map_err(|e| MirilError::Polish(format!("failed to add token to batch: {e}")))?;
        }

        // Evaluate the prompt.
        ctx.decode(&mut batch)
            .map_err(|e| MirilError::Polish(format!("prompt decoding failed: {e}")))?;

        // Generate tokens one by one.
        let mut output = String::new();
        let mut n_decoded = tokens.len();

        let mut sampler =
            LlamaSampler::chain_simple([LlamaSampler::temp(0.1), LlamaSampler::greedy()]);

        for _ in 0..MAX_GENERATION_TOKENS {
            let new_token = sampler.sample(&ctx, -1);

            // Check for end of sequence.
            if self.model.is_eog_token(new_token) {
                break;
            }

            let piece = self
                .model
                .token_to_str(new_token, llama_cpp_2::token::LlamaTokenAttr::all())
                .map_err(|e| MirilError::Polish(format!("token decode error: {e}")))?;
            output.push_str(&piece);

            // Prepare next batch.
            batch.clear();
            batch
                .add(new_token, n_decoded as i32, &[0], true)
                .map_err(|e| MirilError::Polish(format!("failed to add generated token: {e}")))?;

            ctx.decode(&mut batch)
                .map_err(|e| MirilError::Polish(format!("generation decoding failed: {e}")))?;

            n_decoded += 1;
        }

        Ok(output.trim().to_string())
    }
}

impl PolishBackend for LlamaCppBackend {
    fn polish(&self, raw_text: &str, context: &PolishContext) -> Result<String, MirilError> {
        if raw_text.trim().is_empty() {
            return Ok(String::new());
        }

        let prompt = build_prompt(raw_text, context);
        tracing::debug!(
            "llama-cpp polish: prompt length = {} chars, model = {}",
            prompt.len(),
            self.model_path.display()
        );

        let result = self.generate(&prompt)?;

        tracing::debug!(
            "llama-cpp polish: input {} chars -> output {} chars",
            raw_text.len(),
            result.len()
        );

        Ok(result)
    }

    fn name(&self) -> &str {
        "llama-cpp"
    }
}

impl std::fmt::Debug for LlamaCppBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlamaCppBackend")
            .field("model_path", &self.model_path)
            .field("n_ctx", &self.n_ctx)
            .field("n_gpu_layers", &self.n_gpu_layers)
            .finish()
    }
}
