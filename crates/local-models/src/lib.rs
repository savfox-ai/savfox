//! Local model services. Callers resolve provider configuration and HTTP policy.
#[cfg(feature = "lmstudio")]
pub mod lmstudio;
#[cfg(feature = "ollama")]
pub mod ollama;
