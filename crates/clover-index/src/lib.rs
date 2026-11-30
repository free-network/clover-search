//! Index format, tokenizer, query and ranking. Shared by builder, CLI and UI (wasm).

/// Split text into index terms. The builder (via tantivy) and the UI must use this same function.
// ponytail: placeholder split; replaced by the real tokenizer (segmentation, NFKC, stemming).
pub fn tokenize(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_lowercase)
        .collect()
}
