//! Tar archives of local files whose layout is computed up front, so any byte of
//! the archive can be produced on demand without staging it on disk.

use std::fs::{self, File, Metadata};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use super::Error;

const BLOCK: u64 = 512;
/// Two zero blocks end a tar archive.
const TRAILER: u64 = 2 * BLOCK;

#[derive(Debug)]
pub struct Layout {
    members: Vec<Member>,
    len: u64,
}

#[derive(Debug)]
struct Member {
    start: u64,
    /// Header blocks, including any GNU long-name record.
    header: Vec<u8>,
    /// `None` for folders.
    source: Option<PathBuf>,
    size: u64,
}

impl Member {
    fn end(&self) -> u64 {
        self.start + self.header.len() as u64 + self.size.div_ceil(BLOCK) * BLOCK
    }
}

struct Found {
    source: PathBuf,
    name: PathBuf,
    meta: Metadata,
}

impl Layout {
    /// Lays out `roots`; a single folder is archived by its contents. Symbolic links
    /// and special files are left out and counted. Blocking.
    pub fn scan(roots: &[PathBuf]) -> io::Result<(Self, usize)> {
        let mut found = Vec::new();
        let mut skipped = 0;
        match roots {
            [root] if fs::metadata(root)?.is_dir() => walk(root, Path::new(""), &mut found, &mut skipped)?,
            _ => {
                for root in roots {
                    let name = root.file_name().map(PathBuf::from).ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidInput, format!("无效的路径：{}", root.display()))
                    })?;
                    visit(root.clone(), name, fs::metadata(root)?, &mut found, &mut skipped)?;
                }
            }
        }

        let mut builder = tar::Builder::new(Vec::new());
        let mut members = Vec::with_capacity(found.len());
        let mut offset = 0;
        for Found { source, name, meta } in found {
            let is_dir = meta.is_dir();
            let size = if is_dir { 0 } else { meta.len() };
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(if is_dir { tar::EntryType::Directory } else { tar::EntryType::Regular });
            header.set_size(size);
            header.set_mode(if is_dir { 0o755 } else { 0o644 });
            let modified = meta.modified().ok().and_then(|time| time.duration_since(UNIX_EPOCH).ok());
            header.set_mtime(modified.map_or(0, |since| since.as_secs()));
            // With empty data the builder emits exactly the header blocks.
            builder.append_data(&mut header, &name, io::empty())?;
            let member = Member {
                start: offset,
                header: std::mem::take(builder.get_mut()),
                source: (!is_dir).then_some(source),
                size,
            };
            offset = member.end();
            members.push(member);
        }
        Ok((Self { members, len: offset + TRAILER }, skipped))
    }

    /// Size of the archive in bytes.
    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn reader(self: &Arc<Self>) -> Reader {
        Reader { layout: Arc::clone(self), pos: 0, open: None }
    }
}

fn visit(source: PathBuf, name: PathBuf, meta: Metadata, found: &mut Vec<Found>, skipped: &mut usize) -> io::Result<()> {
    if meta.is_dir() {
        found.push(Found { source: source.clone(), name: name.clone(), meta });
        walk(&source, &name, found, skipped)
    } else if meta.is_file() {
        found.push(Found { source, name, meta });
        Ok(())
    } else {
        *skipped += 1;
        Ok(())
    }
}

fn walk(dir: &Path, prefix: &Path, found: &mut Vec<Found>, skipped: &mut usize) -> io::Result<()> {
    let mut children = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
    children.sort_by_key(fs::DirEntry::file_name);
    for child in children {
        let meta = fs::symlink_metadata(child.path())?;
        visit(child.path(), prefix.join(child.file_name()), meta, found, skipped)?;
    }
    Ok(())
}

/// Reads the archive described by a [`Layout`], at any offset.
pub struct Reader {
    layout: Arc<Layout>,
    pos: u64,
    open: Option<(usize, File)>,
}

impl Reader {
    fn read_member(&mut self, index: usize, offset: u64, out: &mut [u8]) -> io::Result<usize> {
        let member = &self.layout.members[index];
        let source = member.source.as_deref().expect("only files carry data");
        let want = (member.size - offset).min(out.len() as u64) as usize;
        let file = match &mut self.open {
            Some((open, file)) if *open == index => file,
            slot => &mut slot.insert((index, File::open(source)?)).1,
        };
        file.seek(SeekFrom::Start(offset))?;
        match file.read(&mut out[..want])? {
            0 => Err(io::Error::other(Error::Changed)),
            count => Ok(count),
        }
    }
}

impl Read for Reader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let layout = Arc::clone(&self.layout);
        if out.is_empty() || self.pos >= layout.len {
            return Ok(0);
        }
        let index = layout.members.partition_point(|member| member.start <= self.pos);
        let count = match index.checked_sub(1).map(|index| (index, &layout.members[index])) {
            Some((index, member)) if self.pos < member.end() => {
                let offset = self.pos - member.start;
                let header = member.header.len() as u64;
                if offset < header {
                    let available = &member.header[offset as usize..];
                    let count = available.len().min(out.len());
                    out[..count].copy_from_slice(&available[..count]);
                    count
                } else if offset - header < member.size {
                    self.read_member(index, offset - header, out)?
                } else {
                    zero(out, member.end() - self.pos)
                }
            }
            _ => zero(out, layout.len - self.pos),
        };
        self.pos += count as u64;
        Ok(count)
    }
}

impl Seek for Reader {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        let target = match position {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::Current(delta) => self.pos.checked_add_signed(delta),
            SeekFrom::End(delta) => self.layout.len.checked_add_signed(delta),
        };
        self.pos = target.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before start"))?;
        Ok(self.pos)
    }
}

fn zero(out: &mut [u8], remaining: u64) -> usize {
    let count = (remaining.min(out.len() as u64)) as usize;
    out[..count].fill(0);
    count
}

/// Unpacks a downloaded archive into `root`, accepting only regular files and
/// folders that stay inside it. Reads `reader` to the end. Blocking.
pub fn extract(reader: impl Read, root: &Path) -> io::Result<()> {
    let invalid = |message: &str| io::Error::new(io::ErrorKind::InvalidData, message.to_owned());
    let mut archive = tar::Archive::new(reader);
    archive.set_preserve_permissions(false);
    archive.set_unpack_xattrs(false);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if !kind.is_file() && !kind.is_dir() {
            return Err(invalid("压缩包中含有不支持的条目"));
        }
        if !entry.unpack_in(root)? {
            return Err(invalid("压缩包中含有越界路径"));
        }
    }
    io::copy(&mut archive.into_inner(), &mut io::sink())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pan115-pack-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn archives_and_extracts_a_tree() {
        let dir = scratch("tree");
        let source = dir.join("photos");
        let long = "n".repeat(150);
        fs::create_dir_all(source.join("trip").join(&long)).unwrap();
        fs::create_dir_all(source.join("empty")).unwrap();
        fs::write(source.join("a.txt"), b"hello").unwrap();
        fs::write(source.join("trip").join(&long).join("b.bin"), vec![9u8; 70_000]).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("a.txt", source.join("link")).unwrap();

        let (layout, skipped) = Layout::scan(std::slice::from_ref(&source)).unwrap();
        assert_eq!(skipped, usize::from(cfg!(unix)));
        let layout = Arc::new(layout);
        let mut archive = Vec::new();
        layout.reader().read_to_end(&mut archive).unwrap();
        assert_eq!(archive.len() as u64, layout.len());

        let mut reader = layout.reader();
        reader.seek(SeekFrom::Start(1000)).unwrap();
        let mut middle = vec![0; 5000];
        reader.read_exact(&mut middle).unwrap();
        assert_eq!(middle, archive[1000..6000]);

        let out = dir.join("out");
        fs::create_dir_all(&out).unwrap();
        extract(archive.as_slice(), &out).unwrap();
        assert_eq!(fs::read(out.join("a.txt")).unwrap(), b"hello");
        assert_eq!(fs::read(out.join("trip").join(&long).join("b.bin")).unwrap(), vec![9u8; 70_000]);
        assert!(out.join("empty").is_dir());
        assert!(!out.join("link").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn archives_several_items_by_name() {
        let dir = scratch("items");
        fs::write(dir.join("one.txt"), b"1").unwrap();
        fs::create_dir_all(dir.join("two")).unwrap();
        fs::write(dir.join("two").join("three.txt"), b"3").unwrap();
        let (layout, _) = Layout::scan(&[dir.join("one.txt"), dir.join("two")]).unwrap();
        let mut archive = Vec::new();
        Arc::new(layout).reader().read_to_end(&mut archive).unwrap();
        let out = dir.join("out");
        fs::create_dir_all(&out).unwrap();
        extract(archive.as_slice(), &out).unwrap();
        assert_eq!(fs::read(out.join("one.txt")).unwrap(), b"1");
        assert_eq!(fs::read(out.join("two").join("three.txt")).unwrap(), b"3");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refuses_escaping_paths() {
        let dir = scratch("escape");
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(1);
        let name = b"../evil.txt";
        header.as_old_mut().name[..name.len()].copy_from_slice(name);
        header.set_cksum();
        let mut archive = Vec::new();
        archive.extend_from_slice(header.as_bytes());
        archive.extend_from_slice(b"x");
        archive.resize(archive.len() + 511 + 1024, 0);
        let out = dir.join("out");
        fs::create_dir_all(&out).unwrap();
        assert!(extract(archive.as_slice(), &out).is_err());
        assert!(!dir.join("evil.txt").exists());

        let mut link = tar::Header::new_gnu();
        link.set_entry_type(tar::EntryType::Symlink);
        link.set_path("link").unwrap();
        link.set_link_name("/etc").unwrap();
        link.set_size(0);
        link.set_cksum();
        let mut archive = link.as_bytes().to_vec();
        archive.resize(archive.len() + 1024, 0);
        assert!(extract(archive.as_slice(), &out).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
