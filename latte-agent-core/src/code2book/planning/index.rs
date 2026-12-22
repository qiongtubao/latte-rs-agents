//! Read paths from the pinned tree, never the worktree. Only graph metadata
//! survives cache eviction. One Git process serves both discovery and rereads.
use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

const CACHE_BYTES: usize = 8 * 1024 * 1024;

struct Batch {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Drop for Batch {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Batch {
    fn start(cwd: &Path) -> std::io::Result<Self> {
        let mut child = Command::new("git")
            .current_dir(cwd)
            .args(["cat-file", "--batch-command"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        Ok(Self {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
        })
    }

    fn header(&mut self, command: &str, object: &str) -> std::io::Result<String> {
        writeln!(self.input, "{command} {object}")?;
        self.input.flush()?;
        let mut line = String::new();
        if self.output.read_line(&mut line)? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        Ok(line)
    }

    fn read(&mut self, object: &str) -> std::io::Result<Result<String, &'static str>> {
        let header = self.header("info", object)?;
        let mut fields = header.split_whitespace();
        let oid = fields.next().unwrap_or_default();
        if !matches!(oid.len(), 40 | 64)
            || !oid.bytes().all(|b| b.is_ascii_hexdigit())
            || fields.next() != Some("blob")
        {
            return Ok(Err("not_blob"));
        }
        let size = fields
            .next()
            .and_then(|n| n.parse::<usize>().ok())
            .ok_or(std::io::ErrorKind::InvalidData)?;
        if size > MAX_SOURCE_BYTES {
            return Ok(Err("file_too_large"));
        }
        if self.header("contents", oid)? != header {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        let mut data = vec![0; size + 1];
        self.output.read_exact(&mut data)?;
        if data.pop() != Some(b'\n') {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        Ok(String::from_utf8(data).map_err(|_| "invalid_utf8"))
    }
}

pub(super) struct Sources<'a> {
    cwd: &'a Path,
    revision: &'a str,
    batch: Option<Batch>,
    cache: BTreeMap<String, String>,
    bytes: usize,
}

impl<'a> Sources<'a> {
    pub(super) fn new(cwd: &'a Path, revision: &'a str) -> Self {
        Self {
            cwd,
            revision,
            batch: Batch::start(cwd).ok(),
            cache: BTreeMap::new(),
            bytes: 0,
        }
    }

    fn load(&mut self, path: &str) -> Result<String, &'static str> {
        if !safe_path(path)
            || self.revision.len() < 40
            || !self.revision.bytes().all(|n| n.is_ascii_hexdigit())
        {
            return Err("invalid_reference");
        }
        if let Some(batch) = &mut self.batch {
            match batch.read(&format!("{}:{path}", self.revision)) {
                Ok(result) => return result,
                // Older Git or an interrupted pipe. Never reuse a desynchronized stream.
                Err(_) => self.batch = None,
            }
        }
        source_text(self.cwd, self.revision, path).map_err(|_| "unreadable")
    }

    pub(super) fn read(&mut self, path: &str) -> Result<&str, &'static str> {
        if !self.cache.contains_key(path) {
            let text = self.load(path)?;
            if self.bytes + text.len() > CACHE_BYTES {
                self.cache.clear();
                self.bytes = 0;
            }
            self.bytes += text.len();
            self.cache.insert(path.to_owned(), text);
        }
        Ok(&self.cache[path])
    }

    pub(super) fn get(&mut self, path: &str) -> Option<&str> {
        self.read(path).ok()
    }
}
