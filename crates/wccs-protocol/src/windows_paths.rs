//! Windows destination names validated on both the server and the client.
pub(crate) fn component(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    !name.is_empty()
        && name.encode_utf16().count() <= 255
        && !name.ends_with(['.', ' '])
        && !name
            .chars()
            .any(|c| c.is_control() || "\\/:*?\"<>|".contains(c))
        && !name.eq_ignore_ascii_case("CONIN$")
        && !name.eq_ignore_ascii_case("CONOUT$")
        && ![
            "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
            "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
            "COM¹", "COM²", "COM³", "LPT¹", "LPT²", "LPT³",
        ]
        .contains(&stem.as_str())
}

/// Paths use forward slashes. An omitted parent directory is implicit.
pub(crate) fn distinct_tree<'a>(
    files: impl Iterator<Item = &'a str>,
    directories: impl Iterator<Item = &'a str>,
) -> bool {
    let mut entries: Vec<_> = files
        .map(|path| (path, true))
        .chain(directories.map(|path| (path, false)))
        .map(|(path, file)| {
            let mut key = path.to_lowercase();
            // Sorting with the separator keeps a path adjacent to its first descendant.
            key.push('/');
            (key, file)
        })
        .collect();
    entries.sort_unstable();
    entries.windows(2).all(|pair| {
        let (previous, file) = &pair[0];
        let next = &pair[1].0;
        previous != next && !(*file && next.starts_with(previous))
    })
}
