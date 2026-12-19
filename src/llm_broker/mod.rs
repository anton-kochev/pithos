//! Host-held LLM provider credentials. Pi in the container sees only
//! placeholder entries in `auth.json` and reaches configured LLM APIs through
//! a per-run host HTTPS proxy that refreshes tokens on the Mac and injects
//! real credentials upstream.

#[allow(dead_code)] // Wired into proxy and CLI in the next commits.
pub(crate) mod policy;
#[allow(dead_code)] // Wired into proxy and CLI in the next commits.
pub(crate) mod refresh;
#[allow(dead_code)] // Wired into proxy and CLI in the next commits.
pub(crate) mod store;

/// Host directory holding `~/.config/pithos/llm/auth.json` and `auth.lock`.
pub(crate) const ENV_DIR: &str = ".config/pithos/llm";
