//! Safe path expansion, normalization, and existence validation for `reveal_path`.

use std::fs;
use std::path::{Component, Path, PathBuf};

use furifuri_core::is_bidi_control;

use crate::error::DesktopActionError;

/// Expands a leading `~` (or `~/...`) using the supplied `home_dir`, rejecting NUL bytes,
/// control characters, Unicode BiDi override characters, empty paths, and unsupported
/// `~otheruser` forms.
pub fn expand_tilde_with_home(
    raw: &str,
    home_dir: Option<&Path>,
) -> Result<PathBuf, DesktopActionError> {
    if raw.contains('\0')
        || raw
            .chars()
            .any(|c| c.is_control() || is_bidi_control(c))
    {
        return Err(DesktopActionError::SecurityBlocked(
            "path must not contain NUL, control, or BiDi override characters".to_owned(),
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DesktopActionError::InvalidArgument(
            "path must not be empty".to_owned(),
        ));
    }

    if trimmed == "~" {
        let home = home_dir.ok_or_else(|| {
            DesktopActionError::InvalidArgument("cannot expand `~`: home directory unavailable".to_owned())
        })?;
        return Ok(home.to_path_buf());
    }

    if let Some(rest) = trimmed.strip_prefix("~/").or_else(|| trimmed.strip_prefix("~\\")) {
        let home = home_dir.ok_or_else(|| {
            DesktopActionError::InvalidArgument("cannot expand `~/`: home directory unavailable".to_owned())
        })?;
        return Ok(home.join(rest));
    }

    if trimmed.starts_with('~') {
        return Err(DesktopActionError::InvalidArgument(
            "unsupported tilde user expansion; use `~` or `~/...`".to_owned(),
        ));
    }

    Ok(PathBuf::from(trimmed))
}

fn resolve_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn lexically_normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Expands `~`, resolves relative paths, verifies the path exists on disk, and returns
/// a normalized path suitable for Finder selection (`activateFileViewerSelectingURLs`).
pub fn expand_and_validate_reveal_path(raw: &str) -> Result<PathBuf, DesktopActionError> {
    expand_and_validate_reveal_path_with_home(raw, resolve_home_dir().as_deref())
}

/// Deterministic variant accepting an explicit `home_dir` for isolated unit tests.
pub fn expand_and_validate_reveal_path_with_home(
    raw: &str,
    home_dir: Option<&Path>,
) -> Result<PathBuf, DesktopActionError> {
    let expanded = expand_tilde_with_home(raw, home_dir)?;
    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .map_err(|err| {
                DesktopActionError::ExecutionFailed(format!(
                    "failed to resolve current directory: {err}"
                ))
            })?
            .join(expanded)
    };

    // Use `symlink_metadata` so valid symlinks can also be highlighted in Finder without
    // accidentally rejecting dangling or symlinked entries unless completely absent.
    if fs::symlink_metadata(&absolute).is_err() {
        return Err(DesktopActionError::NotFound(format!(
            "path does not exist: {}",
            absolute.display()
        )));
    }

    match fs::canonicalize(&absolute) {
        Ok(canonical) => Ok(canonical),
        Err(_) => Ok(lexically_normalize(&absolute)),
    }
}
