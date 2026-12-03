use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    error::Error,
    fs::{self, File, Metadata},
    io::{self, Read},
    path::Path,
};

const MANIFEST: &str = "wccs-web-manifest.json";
const MAX_MANIFEST: u64 = 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    files: Vec<(String, String)>,
}

fn linked(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.is_symlink()
    }
}

pub(super) fn verify(root: &Path) -> Result<(String, usize), Box<dyn Error>> {
    let path = root.join(MANIFEST);
    let meta = fs::symlink_metadata(&path).map_err(|e| format!("{MANIFEST}: {e}"))?;
    if !meta.is_file() || linked(&meta) || meta.len() > MAX_MANIFEST {
        return Err("Web 发布清单必须是 1 MiB 以内的普通文件".into());
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_MANIFEST + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_MANIFEST {
        return Err("Web 发布清单超限".into());
    }
    let manifest: Manifest = serde_json::from_slice(&bytes)?;
    let count = manifest.files.len();
    let mut files: BTreeMap<_, _> = manifest.files.into_iter().collect();
    if manifest.version != 1
        || files.len() != count
        || !files.contains_key("index.html")
        || !files.keys().any(|p| p.ends_with(".js"))
        || !files.keys().any(|p| p.ends_with(".css"))
    {
        return Err("Web 发布清单无效或缺少管理台入口文件".into());
    }
    // Only paths discovered on disk are opened. The release root may be reached
    // through the operator's current symlink; entries inside it must be regular.
    let mut pending = vec![(root.to_owned(), String::new())];
    while let Some((directory, prefix)) = pending.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| "Web 文件名编码无效")?;
            let relative = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if relative == MANIFEST {
                continue;
            }
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)?;
            if linked(&meta) {
                return Err(format!("Web 发布目录含链接 {relative}").into());
            }
            if meta.is_dir() {
                let prefix = format!("{relative}/");
                if !files
                    .range(prefix.clone()..)
                    .next()
                    .is_some_and(|(name, _)| name.starts_with(&prefix))
                {
                    return Err(format!("Web 发布目录含清单外目录 {relative}").into());
                }
                pending.push((path, relative));
                continue;
            }
            let Some(expected) = files.remove(&relative) else {
                return Err(format!("Web 发布目录含清单外项目 {relative}").into());
            };
            if !meta.is_file() {
                return Err(format!("Web 资源须为普通文件 {relative}").into());
            }
            let mut hash = Sha256::new();
            io::copy(&mut File::open(path)?, &mut hash)?;
            if format!("{:x}", hash.finalize()) != expected {
                return Err(format!("Web 资源摘要不符 {relative}").into());
            }
        }
    }
    if let Some(missing) = files.keys().next() {
        return Err(format!("Web 发布目录缺少 {missing}").into());
    }
    Ok((format!("{:x}", Sha256::digest(bytes)), count))
}
