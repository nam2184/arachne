//! Pictures from tools and from the user.
//!
//! Messages in Arachne are text. A picture is kept as a file, and a short mark
//! such as `[image 3f2a….png]` stands for it in the text. Providers that can
//! show pictures to the model put the file back in its place.

use std::path::PathBuf;

use base64::Engine;
use sha2::{Digest, Sha256};

const OPEN: &str = "[image ";
const KINDS: [(&str, &str); 4] = [
    ("png", "image/png"),
    ("jpeg", "image/jpeg"),
    ("webp", "image/webp"),
    ("gif", "image/gif"),
];
/// Providers refuse larger ones.
const LARGEST: usize = 5 * 1024 * 1024;
const KEPT_FOR: std::time::Duration = std::time::Duration::from_secs(30 * 24 * 60 * 60);

fn folder() -> PathBuf {
    crate::paths::cache_dir().join("images")
}

/// Keeps a picture and returns the text that stands for it.
pub fn keep(mime: &str, base64: &str) -> String {
    let mime = if mime == "image/jpg" { "image/jpeg" } else { mime };
    let Some((kind, _)) = KINDS.iter().find(|(_, name)| *name == mime) else {
        return format!("(a picture of the type {mime}, which cannot be shown)");
    };
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(base64.trim()) else {
        return "(a damaged picture)".to_string();
    };
    if bytes.len() > LARGEST {
        return format!("(a picture of {} MB, which is too large)", bytes.len() >> 20);
    }
    let hash: String = Sha256::digest(&bytes)
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let name = format!("{hash}.{kind}");
    let folder = folder();
    let written = std::fs::create_dir_all(&folder)
        .and_then(|()| std::fs::write(folder.join(&name), bytes));
    match written {
        Ok(()) => format!("{OPEN}{name}]"),
        Err(error) => format!("(a picture that could not be saved: {error})"),
    }
}

/// The names of the pictures a text stands for.
pub fn marks(text: &str) -> impl Iterator<Item = &str> {
    text.split(OPEN).skip(1).filter_map(|rest| {
        let name = &rest[..rest.find(']')?];
        let (hash, kind) = name.split_once('.')?;
        // Only names made above, so that a text cannot name another file.
        let known = hash.len() == 32
            && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
            && KINDS.iter().any(|(name, _)| *name == kind);
        known.then_some(name)
    })
}

/// The type and the base64 of a picture, by the name in its mark.
pub fn load(name: &str) -> Option<(&'static str, String)> {
    let kind = name.rsplit('.').next()?;
    let (_, mime) = KINDS.iter().find(|(name, _)| *name == kind)?;
    let bytes = std::fs::read(folder().join(name)).ok()?;
    Some((mime, base64::engine::general_purpose::STANDARD.encode(bytes)))
}

/// Removes pictures nobody has made or seen for a month.
pub fn remove_old() {
    for file in std::fs::read_dir(folder()).into_iter().flatten().flatten() {
        let age = file.metadata().and_then(|data| data.modified());
        let age = age.ok().and_then(|time| time.elapsed().ok());
        if age.is_some_and(|age| age > KEPT_FOR) {
            let _ = std::fs::remove_file(file.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_name_only_kept_pictures() {
        let good = format!("a [image {}.png] b", "0a".repeat(16));
        assert_eq!(marks(&good).count(), 1);
        for text in ["[image ../../secret.png]", "[image x.png", "[image 12.png]", "none"] {
            assert_eq!(marks(text).count(), 0, "{text}");
        }
    }
}
