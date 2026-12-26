// Copyright 2026 Crosstalk (https://getcrosstalk.app)
// Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.

//! `.crosstalk.json`: limits a team keeps with its project. They can only tighten what each person
//! has chosen, never loosen it.

use crate::common::*;
use serde::Deserialize;
use std::path::Path;

pub const FILE: &str = ".crosstalk.json";

/// A key nobody knows is a mistake, and a limit that was meant must not be ignored without a word.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Rules {
    /// The most a friend's message may lead to in this project.
    #[serde(default = "full")]
    pub level: Safeguard,
    /// Whether files, changes and anything else from this project may be sent at all.
    #[serde(default = "yes")]
    pub share: bool,
}

fn full() -> Safeguard {
    Safeguard::Full
}

fn yes() -> bool {
    true
}

const NONE: Rules = Rules { level: Safeguard::Full, share: true };
/// For a file that can't be read or understood.
const STRICTEST: Rules = Rules { level: Safeguard::Chat, share: false };

/// None if there is no file here.
fn read(dir: &Path) -> Option<Rules> {
    let path = dir.join(FILE);
    // Also true of a link to nowhere, which is a broken file rather than none.
    path.symlink_metadata().ok()?;
    // As an object first: a list would otherwise pass for one with nothing in it.
    let object = std::fs::read(path).ok().and_then(|raw| serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&raw).ok());
    Some(object.and_then(|o| serde_json::from_value(o.into()).ok()).unwrap_or(STRICTEST))
}

/// What applies in a folder: the strictest of its own file and those above it, up to the top of its repository.
pub fn rules(dir: &Path) -> Rules {
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.into());
    let top = dir.ancestors().find(|d| d.join(".git").exists()).unwrap_or(&dir);
    dir.ancestors().take_while(|d| d.starts_with(top)).filter_map(read).fold(NONE, |a, b| Rules { level: a.level.min(b.level), share: a.share && b.share })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_project_can_only_tighten() {
        let root = std::env::temp_dir().join(format!("ct-rules-{}", random_hex(6)));
        let (repo, sub) = (root.join("repo"), root.join("repo/app"));
        std::fs::create_dir_all(&sub).unwrap();
        let put = |dir: &Path, text: &str| std::fs::write(dir.join(FILE), text).unwrap();
        assert_eq!(rules(&sub), NONE);
        put(&root, r#"{"level":"chat"}"#);
        put(&repo, r#"{"level":"read"}"#);
        assert_eq!(rules(&sub), NONE, "without a repository, only the folder itself counts");
        std::fs::create_dir(repo.join(".git")).unwrap();
        assert_eq!(rules(&sub), Rules { level: Safeguard::Read, share: true }, "nothing above the repository counts");
        put(&sub, r#"{"level":"full","share":false}"#);
        assert_eq!(rules(&sub), Rules { level: Safeguard::Read, share: false });
        for broken in ["", "{", "[]", r#"{"levle":"read"}"#, r#"{"level":"most"}"#] {
            put(&sub, broken);
            assert_eq!(rules(&sub), STRICTEST, "{broken}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
