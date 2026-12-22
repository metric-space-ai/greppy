//! EmbeddingGemma prompt templates and tokenizer configuration.
//!
//! This mirrors `crates/embeddinggemma/src/lib.rs` without taking a candle
//! dependency. Token IDs and masks are verified against candle-minted goldens.

use std::borrow::Cow;
use std::path::Path;

use rayon::prelude::*;
use tokenizers::{PostProcessor, Tokenizer, TruncationDirection};

use crate::{gguf::GgufModel, Error, Result};

pub const DEFAULT_MAX_LENGTH: usize = 2048;
pub const DEFAULT_PAD_TOKEN_ID: u32 = 0;
/// Dev/test convenience source for the tokenizer path: the runtime env
/// (`GREPPY_EMBEDDINGGEMMA_TOKENIZER`) rather than a machine-specific
/// hardcoded path, so no local model-cache path is baked into the source.
pub fn plan_tokenizer_path() -> String {
    std::env::var("GREPPY_EMBEDDINGGEMMA_TOKENIZER").unwrap_or_default()
}

/// EmbeddingGemma task prompt selection. The string forms intentionally match
/// the model's SentenceTransformer prompt table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbedTask {
    RetrievalQuery,
    RetrievalDocument,
    CodeRetrievalQuery,
    QuestionAnswering,
    FactVerification,
    Classification,
    Clustering,
    SentenceSimilarity,
}

impl EmbedTask {
    pub fn prompt(self, content: &str) -> String {
        match self {
            Self::RetrievalQuery => format!("task: search result | query: {content}"),
            Self::RetrievalDocument => format!("title: none | text: {content}"),
            Self::CodeRetrievalQuery => format!("task: code retrieval | query: {content}"),
            Self::QuestionAnswering => format!("task: question answering | query: {content}"),
            Self::FactVerification => format!("task: fact checking | query: {content}"),
            Self::Classification => format!("task: classification | query: {content}"),
            Self::Clustering => format!("task: clustering | query: {content}"),
            Self::SentenceSimilarity => format!("task: sentence similarity | query: {content}"),
        }
    }

    pub fn document_with_title(title: Option<&str>, content: &str) -> String {
        format!("title: {} | text: {content}", title.unwrap_or("none"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenizerConfig {
    pub max_length: usize,
    pub pad_token_id: u32,
}

impl Default for TokenizerConfig {
    fn default() -> Self {
        Self {
            max_length: DEFAULT_MAX_LENGTH,
            pad_token_id: DEFAULT_PAD_TOKEN_ID,
        }
    }
}

impl TokenizerConfig {
    pub fn from_gguf(model: &GgufModel) -> Result<Self> {
        let max_length = model.metadata_u32("gemma-embedding.context_length")? as usize;
        if max_length == 0 {
            return Err(Error::InvalidGguf(
                "gemma-embedding.context_length must be non-zero".into(),
            ));
        }
        Ok(Self {
            max_length,
            pad_token_id: model.metadata_u32("tokenizer.ggml.padding_token_id")?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenizedBatch {
    pub token_ids: Vec<Vec<u32>>,
    pub attention_mask: Vec<Vec<u32>>,
}

impl TokenizedBatch {
    pub fn is_empty(&self) -> bool {
        self.token_ids.is_empty()
    }

    pub fn batch_size(&self) -> usize {
        self.token_ids.len()
    }

    pub fn seq_len(&self) -> usize {
        self.token_ids.first().map(Vec::len).unwrap_or(0)
    }
}

#[derive(Debug, Clone)]
pub struct PromptTokenizer {
    /// Without padding and truncation, which only a batch of prompts needs: a
    /// second copy with them took as much memory as the vocabulary.
    tokenizer: Tokenizer,
    config: TokenizerConfig,
}

impl PromptTokenizer {
    pub fn from_file(path: impl AsRef<Path>, config: TokenizerConfig) -> Result<Self> {
        if config.max_length == 0 {
            return Err(Error::Tokenizer(
                "max tokenizer length must be non-zero".into(),
            ));
        }
        let mut tokenizer =
            Tokenizer::from_file(path).map_err(|e| Error::Tokenizer(e.to_string()))?;
        tokenizer
            .with_padding(None)
            .with_truncation(None)
            .map_err(|e| Error::Tokenizer(e.to_string()))?;
        Ok(Self { tokenizer, config })
    }

    pub fn from_plan_path() -> Result<Self> {
        Self::from_file(plan_tokenizer_path(), TokenizerConfig::default())
    }

    pub fn encode_task(&self, task: EmbedTask, content: &str) -> Result<TokenizedBatch> {
        let prompt = task.prompt(content);
        self.encode_prompts([prompt])
    }

    /// Encode a single prompt exactly as text, without padding or truncation.
    pub fn encode_ids(&self, text: &str) -> Result<Vec<u32>> {
        self.tokenizer
            .encode(text, true)
            .map(|enc| enc.get_ids().to_vec())
            .map_err(|e| Error::Tokenizer(e.to_string()))
    }

    /// Encode a text FRAGMENT: no special tokens. A line inside a window is not
    /// a standalone prompt; per-line BOS/EOS would put two foreign tokens into
    /// every line span the head pools over.
    pub fn encode_fragment_ids(&self, text: &str) -> Result<Vec<u32>> {
        self.tokenizer
            .encode(text, false)
            .map(|enc| enc.get_ids().to_vec())
            .map_err(|e| Error::Tokenizer(e.to_string()))
    }

    /// Number of tokens in a single prompt without padding or truncation.
    pub fn token_len(&self, text: &str) -> Result<usize> {
        self.encode_ids(text).map(|ids| ids.len())
    }

    pub fn max_length(&self) -> usize {
        self.config.max_length
    }

    pub fn encode_prompts<S, I>(&self, prompts: I) -> Result<TokenizedBatch>
    where
        S: AsRef<str>,
        I: IntoIterator<Item = S>,
    {
        let prompts = prompts.into_iter().collect::<Vec<_>>();
        if prompts.is_empty() {
            return Ok(TokenizedBatch {
                token_ids: Vec::new(),
                attention_mask: Vec::new(),
            });
        }

        let truncated = prompts
            .iter()
            .map(|prompt| self.truncate_prompt(prompt.as_ref()))
            .collect::<Vec<_>>();
        let prompt_refs = truncated
            .iter()
            .map(|prompt| prompt.as_ref())
            .collect::<Vec<_>>();
        let mut token_ids = prompt_refs
            .into_par_iter()
            .map(|prompt| self.encode_truncated(prompt))
            .collect::<Result<Vec<_>>>()?;
        let seq_len = token_ids.iter().map(Vec::len).max().unwrap_or(0);
        let mut attention_mask = Vec::with_capacity(token_ids.len());
        for ids in &mut token_ids {
            let mut mask = vec![1; ids.len()];
            mask.resize(seq_len, 0);
            attention_mask.push(mask);
            ids.resize(seq_len, self.config.pad_token_id);
        }
        Ok(TokenizedBatch {
            token_ids,
            attention_mask,
        })
    }

    /// The first tokens of a prompt, so many that the special tokens around them
    /// still fit into the maximal length.
    fn encode_truncated(&self, prompt: &str) -> Result<Vec<u32>> {
        let failed = |e: tokenizers::Error| Error::Tokenizer(e.to_string());
        let special = self
            .tokenizer
            .get_post_processor()
            .map_or(0, |processor| processor.added_tokens(false));
        let mut encoding = self.tokenizer.encode(prompt, false).map_err(failed)?;
        encoding.truncate(
            self.config.max_length.saturating_sub(special),
            0,
            TruncationDirection::Right,
        );
        let encoding = self
            .tokenizer
            .post_process(encoding, None, true)
            .map_err(failed)?;
        Ok(encoding.get_ids().to_vec())
    }

    fn truncate_prompt<'a>(&self, prompt: &'a str) -> Cow<'a, str> {
        let max_bytes = self.config.max_length.saturating_mul(128).max(8 * 1024);
        if prompt.len() <= max_bytes {
            return Cow::Borrowed(prompt);
        }
        let mut end = max_bytes;
        while end > 0 && !prompt.is_char_boundary(end) {
            end -= 1;
        }
        Cow::Owned(prompt[..end].to_string())
    }
}
