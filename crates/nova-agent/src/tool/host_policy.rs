//! Host-scoped file tools use a fixed root instead of session-selected projects.
use super::ToolOutput;
use crate::config::HostToolPolicy;
use serde_json::Value;
use std::path::{Component, Path};

pub(super) fn denied() -> ToolOutput {
    ToolOutput {
        content: "Access denied by host tool policy".into(),
        is_error: true,
        child_session: None,
        images: Vec::new(),
    }
}

/// Accept "knowledge/topic.md" or an absolute file within that same directory.
/// Check every component, including dangling links and new Write destinations.
pub(super) async fn markdown_path(policy: &HostToolPolicy, input: &Value) -> Option<String> {
    let raw = input.get("file_path").or_else(|| input.get("path"))?.as_str()?;
    let path = Path::new(raw);
    let root = std::path::absolute(&policy.markdown_root).ok()?;
    let relative = if path.is_absolute() {
        path.strip_prefix(&root).ok()?
    } else {
        path.strip_prefix(root.file_name()?).ok()?
    };
    if relative.extension()? != "md" {
        return None;
    }
    let metadata = tokio::fs::symlink_metadata(&root).await.ok()?;
    if !metadata.is_dir() || is_link(&metadata) {
        return None;
    }
    let mut target = root;
    let mut parts = relative.components().peekable();
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else { return None };
        let text = name.to_str()?;
        if text.starts_with('.') || text.ends_with(['.', ' ']) || text.contains([':', '\\']) {
            return None;
        }
        target.push(name);
        match tokio::fs::symlink_metadata(&target).await {
            Ok(m) if is_link(&m) => return None,
            Ok(m) if parts.peek().is_some() && !m.is_dir() => return None,
            Ok(m) if parts.peek().is_none() && !m.is_file() => return None,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    target.to_str().map(String::from)
}

fn is_link(metadata: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.is_file() && metadata.nlink() > 1 {
            return true;
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    metadata.is_symlink()
}
