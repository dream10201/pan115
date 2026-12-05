//! Local files and folders picked for upload, and their folders on the drive.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::job::file_name;
use crate::api::{Client, Result};

#[derive(Debug, Default)]
pub struct Tree {
    /// Parents come before their children.
    pub dirs: Vec<Dir>,
    pub files: Vec<File>,
    /// Links, special files and anything unreadable.
    pub skipped: usize,
}

#[derive(Debug)]
pub struct Dir {
    /// Index into [`Tree::dirs`]; `None` for the upload destination.
    pub parent: Option<usize>,
    pub name: String,
}

#[derive(Debug)]
pub struct File {
    /// Index into [`Tree::dirs`]; `None` for the upload destination.
    pub dir: Option<usize>,
    pub path: PathBuf,
    pub size: u64,
}

impl Tree {
    /// Walks `roots`, following links only at the top level. Blocking.
    pub fn scan(roots: Vec<PathBuf>) -> Self {
        let mut tree = Self::default();
        let mut pending: Vec<(Option<usize>, PathBuf)> = roots.into_iter().rev().map(|root| (None, root)).collect();
        while let Some((parent, path)) = pending.pop() {
            let meta = if parent.is_none() { fs::metadata(&path) } else { fs::symlink_metadata(&path) };
            match meta {
                Ok(meta) if meta.is_file() => tree.files.push(File { dir: parent, size: meta.len(), path }),
                Ok(meta) if meta.is_dir() => match children(&path) {
                    Ok(children) => {
                        let index = tree.dirs.len();
                        tree.dirs.push(Dir { parent, name: file_name(&path) });
                        pending.extend(children.into_iter().rev().map(|child| (Some(index), child)));
                    }
                    Err(_) => tree.skipped += 1,
                },
                _ => tree.skipped += 1,
            }
        }
        tree
    }

    /// Creates the folders under `root`, merging into folders of the same name that
    /// already exist, and returns the drive id of each entry of [`Tree::dirs`].
    pub async fn mirror(&self, client: &Client, root: &str) -> Result<Vec<String>> {
        let mut ids: Vec<String> = Vec::with_capacity(self.dirs.len());
        let mut created = Vec::with_capacity(self.dirs.len());
        let mut existing: HashMap<String, HashMap<String, String>> = HashMap::new();
        for dir in &self.dirs {
            let (parent, parent_created) = match dir.parent {
                Some(index) => (ids[index].clone(), created[index]),
                None => (root.to_owned(), false),
            };
            if !parent_created && !existing.contains_key(&parent) {
                existing.insert(parent.clone(), client.subfolders(&parent).await?);
            }
            let found = existing.get(&parent).and_then(|names| names.get(&dir.name)).cloned();
            created.push(found.is_none());
            let id = match found {
                Some(id) => id,
                None => {
                    let id = client.mkdir(&parent, &dir.name).await?;
                    if let Some(names) = existing.get_mut(&parent) {
                        names.insert(dir.name.clone(), id.clone());
                    }
                    id
                }
            };
            ids.push(id);
        }
        Ok(ids)
    }
}

fn children(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut children = fs::read_dir(dir)?.map(|entry| entry.map(|entry| entry.path())).collect::<io::Result<Vec<_>>>()?;
    children.sort();
    Ok(children)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_folders_parents_first() {
        let root = std::env::temp_dir().join(format!("pan115-tree-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("photos/trip/day1")).unwrap();
        fs::create_dir_all(root.join("photos/empty")).unwrap();
        fs::write(root.join("photos/a.txt"), b"hello").unwrap();
        fs::write(root.join("photos/trip/day1/b.bin"), [7; 10]).unwrap();
        fs::write(root.join("notes.md"), b"x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("notes.md"), root.join("photos/link.md")).unwrap();

        let tree = Tree::scan(vec![root.join("photos"), root.join("notes.md"), root.join("missing")]);
        let dirs: Vec<_> = tree.dirs.iter().map(|dir| (dir.parent, dir.name.as_str())).collect();
        assert_eq!(dirs, [(None, "photos"), (Some(0), "empty"), (Some(0), "trip"), (Some(2), "day1")]);
        let files: Vec<_> = tree.files.iter().map(|file| (file.dir, file_name(&file.path), file.size)).collect();
        assert_eq!(files, [(Some(0), "a.txt".into(), 5), (Some(3), "b.bin".into(), 10), (None, "notes.md".into(), 1)]);
        assert_eq!(tree.skipped, if cfg!(unix) { 2 } else { 1 });
        fs::remove_dir_all(root).unwrap();
    }
}
