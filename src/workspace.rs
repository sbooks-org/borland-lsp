use crate::borland::{Model, Project};
use crate::index::{Index, Source};
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::cell::OnceCell;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use url::Url;

pub fn path(uri: &str) -> Option<PathBuf> {
    Url::parse(uri).ok()?.to_file_path().ok()
}
fn uri(file: &Path) -> Result<String> {
    Ok(Url::from_file_path(file)
        .ok()
        .context("non-absolute source path")?
        .into())
}
pub fn is_asm(file: &Path) -> bool {
    matches!(ext(file).as_str(), "ASM" | "EQU" | "ASI" | "INC")
}
pub fn is_c(file: &Path) -> bool {
    matches!(ext(file).as_str(), "C" | "H")
}
fn ext(file: &Path) -> String {
    file.extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_uppercase()
}

pub fn position(value: &Value) -> (usize, usize) {
    (
        value["line"].as_u64().unwrap_or(0) as usize,
        value["character"].as_u64().unwrap_or(0) as usize,
    )
}
fn offset(text: &str, pos: &Value) -> Result<usize> {
    let (line, col) = position(pos);
    let start = if line == 0 {
        0
    } else {
        text.match_indices('\n')
            .nth(line - 1)
            .context("edit past last line")?
            .0
            + 1
    };
    let mut n = 0;
    for (i, c) in text[start..].char_indices() {
        if n == col || c == '\r' || c == '\n' {
            return Ok(start + i);
        }
        n += c.len_utf16();
        ensure!(n <= col, "edit splits a surrogate pair");
    }
    Ok(text.len())
}

fn update(text: &mut String, changes: &Value) -> Result<()> {
    for change in changes.as_array().context("missing edits")? {
        let new = change["text"].as_str().context("missing edit text")?;
        if let Some(range) = change.get("range") {
            let start = offset(text, &range["start"])?;
            let end = offset(text, &range["end"])?;
            ensure!(start <= end, "backwards edit");
            text.replace_range(start..end, new);
        } else {
            text.clear();
            text.push_str(new);
        }
    }
    Ok(())
}

#[derive(PartialEq, Eq, Clone)]
enum Stamp {
    Disk(SystemTime, u64),
    Open(u64),
}
struct Buffer {
    text: String,
    generation: u64,
}
pub struct Workspace {
    pub source: PathBuf,
    pub files: Vec<Source>,
    variants: Vec<(Vec<String>, OnceCell<Index>)>,
    stamps: BTreeMap<PathBuf, Stamp>,
    buffers: HashMap<PathBuf, Buffer>,
    pub c: Project,
    pub include_paths: Vec<PathBuf>,
    c_stamps: Vec<(PathBuf, Stamp)>,
    generation: u64,
}

impl Workspace {
    pub fn new(root: PathBuf, options: &Value) -> Result<Self> {
        let source = root.join(options["source"].as_str().unwrap_or("SOURCE"));
        let model = Model::parse(options["memoryModel"].as_str().unwrap_or("medium"))?;
        let mut common = vec![model.define()];
        let include_paths = options["includePaths"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|value| root.join(value))
            .collect();
        if let Some(extra) = options["defines"].as_array() {
            common.extend(extra.iter().filter_map(Value::as_str).map(str::to_owned));
        }
        let mut cga = common.clone();
        cga.push("FITFCGA".into());
        let mut mcga = cga.clone();
        mcga.push("FITFMCGA".into());
        let mut plasma = cga.clone();
        plasma.push("FITFMONO".into());
        let active = match options["target"].as_str().unwrap_or("ega") {
            "ega" | "ega286" => 0,
            "cga" => 1,
            "mcga" => 2,
            "plasma" => 3,
            other => bail!("unknown target: {other}"),
        };
        let mut variants = vec![common, cga, mcga, plasma];
        variants.swap(0, active);
        Ok(Self {
            source,
            c: Project::new(variants[0].clone(), model, options),
            include_paths,
            c_stamps: Vec::new(),
            files: Vec::new(),
            variants: variants.into_iter().map(|v| (v, OnceCell::new())).collect(),
            stamps: BTreeMap::new(),
            buffers: HashMap::new(),
            generation: 0,
        })
    }

    pub fn sync(&mut self, file: &Path, method: &str, params: &Value) -> Result<()> {
        self.generation += 1;
        match method {
            "textDocument/didOpen" => {
                let text = params["textDocument"]["text"]
                    .as_str()
                    .context("missing document text")?;
                self.buffers.insert(
                    file.to_owned(),
                    Buffer {
                        text: text.to_owned(),
                        generation: self.generation,
                    },
                );
            }
            "textDocument/didChange" => {
                let buffer = self
                    .buffers
                    .get_mut(file)
                    .context("change to unopened file")?;
                update(&mut buffer.text, &params["contentChanges"])?;
                buffer.generation = self.generation;
            }
            "textDocument/didClose" => {
                self.buffers.remove(file);
            }
            _ => {}
        }
        Ok(())
    }

    pub fn is_open(&self, file: &Path) -> bool {
        self.buffers.contains_key(file)
    }

    pub fn buffer(&self, file: &Path) -> &str {
        &self.buffers[file].text
    }

    fn stamp(&self, file: &Path) -> Result<Stamp> {
        if let Some(b) = self.buffers.get(file) {
            return Ok(Stamp::Open(b.generation));
        }
        let meta = fs::metadata(file)?;
        Ok(Stamp::Disk(meta.modified()?, meta.len()))
    }

    fn paths(&self, select: fn(&Path) -> bool) -> Result<BTreeMap<PathBuf, Stamp>> {
        let mut paths = BTreeMap::new();
        for entry in fs::read_dir(&self.source)? {
            let p = entry?.path();
            if select(&p) && !self.buffers.contains_key(&p) {
                let stamp = self.stamp(&p)?;
                paths.insert(p, stamp);
            }
        }
        for (p, b) in &self.buffers {
            if select(p) && p.parent() == Some(self.source.as_path()) {
                paths.insert(p.clone(), Stamp::Open(b.generation));
            }
        }
        Ok(paths)
    }

    fn text(&self, path: &Path) -> Result<std::borrow::Cow<'_, str>> {
        if let Some(b) = self.buffers.get(path) {
            return Ok((&b.text[..]).into());
        }
        let bytes = fs::read(path)?;
        Ok(match String::from_utf8(bytes) {
            Ok(text) => text,
            // DOS sources use one byte per character. Keep offsets stable in comments.
            Err(e) => e.into_bytes().into_iter().map(char::from).collect(),
        }
        .into())
    }

    pub fn refresh(&mut self) -> Result<()> {
        let stamps = self.paths(is_asm)?;
        if stamps == self.stamps {
            return Ok(());
        }
        let mut changed = self.stamps.keys().ne(stamps.keys());
        if changed {
            let mut files = Vec::with_capacity(stamps.len());
            for path in stamps.keys() {
                files.push(Source {
                    name: path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                    uri: uri(path)?,
                    lines: self.text(path)?.lines().map(str::to_owned).collect(),
                });
            }
            self.files = files;
        } else {
            for (i, (path, stamp)) in stamps.iter().enumerate() {
                if self.stamps.get(path) == Some(stamp) {
                    continue;
                }
                let text = self.text(path)?;
                if text
                    .lines()
                    .ne(self.files[i].lines.iter().map(String::as_str))
                {
                    self.files[i].lines = text.lines().map(str::to_owned).collect();
                    changed = true;
                }
            }
        }
        self.stamps = stamps;
        if !changed {
            return Ok(());
        }
        for (_, cell) in &mut self.variants {
            cell.take();
        }
        Ok(())
    }

    pub fn indexes(&self) -> impl Iterator<Item = &Index> {
        self.variants
            .iter()
            .map(|(defs, cell)| cell.get_or_init(|| Index::build(&self.files, defs)))
    }
    pub fn active(&self) -> &Index {
        self.indexes().next().unwrap()
    }
    pub fn assembly(&self, uri: &str, line: Option<usize>) -> Result<(usize, &Index)> {
        let file_path = path(uri).context("invalid assembly URI")?;
        let file = self
            .files
            .iter()
            .position(|f| {
                file_path
                    .file_name()
                    .is_some_and(|name| name == f.name.as_str())
            })
            .context("assembly file outside source directory")?;
        let line = line.filter(|&n| {
            self.files[file]
                .lines
                .get(n)
                .is_some_and(|s| !s.trim().is_empty())
        });
        // Use the actual include context when editing an inactive display backend.
        let index = self
            .indexes()
            .find(|index| index.contains(file, line))
            .unwrap_or_else(|| self.active());
        Ok((file, index))
    }

    pub fn refresh_c(&mut self) -> Result<()> {
        let mut entries: Vec<_> = self.paths(is_c)?.into_iter().collect();
        let roots = entries.len();
        for dir in self.include_paths.iter().filter(|dir| **dir != self.source) {
            let mut dirs = vec![dir.clone()];
            while let Some(sub) = dirs.pop() {
                for entry in fs::read_dir(sub)? {
                    let entry = entry?;
                    let file = entry.path();
                    if entry.file_type()?.is_dir() {
                        dirs.push(file);
                    } else if ext(&file) == "H" {
                        let stamp = self.stamp(&file)?;
                        entries.push((file, stamp));
                    }
                }
            }
        }
        if self.c_stamps == entries {
            return Ok(());
        }
        if entries
            .iter()
            .map(|e| &e.0)
            .ne(self.c_stamps.iter().map(|e| &e.0))
        {
            let mut files = Vec::with_capacity(entries.len());
            for (path, _) in &entries {
                let relative = std::iter::once(&self.source)
                    .chain(&self.include_paths)
                    .find_map(|dir| path.strip_prefix(dir).ok())
                    .context("header outside include path")?;
                files.push(Source {
                    name: relative.to_string_lossy().into_owned(),
                    uri: uri(path)?,
                    // clangd's preamble tracks dirty header sizes. Keep CRLF
                    // and a final empty line when producing its in-memory view.
                    lines: self.text(path)?.split('\n').map(str::to_owned).collect(),
                });
            }
            self.c.replace(files, roots);
        } else {
            for (i, (path, stamp)) in entries.iter().enumerate() {
                if self.c_stamps[i].1 == *stamp {
                    continue;
                }
                let text = self.text(path)?;
                if text
                    .split('\n')
                    .ne(self.c.files[i].lines.iter().map(String::as_str))
                {
                    self.c.files[i].lines = text.split('\n').map(str::to_owned).collect();
                    self.c.invalidate(i);
                }
            }
        }
        self.c_stamps = entries;
        Ok(())
    }
    pub fn c_id(&self, path: &Path) -> Result<usize> {
        self.c_stamps
            .iter()
            .position(|(p, _)| p == path)
            .context("C source outside workspace")
    }
    pub fn clang_flags(&self) -> Vec<String> {
        let mut flags: Vec<String> = [
            "-xc",
            "-std=gnu89",
            "--target=i386-pc-windows-msvc",
            "-fms-extensions",
            "-fasm-blocks",
            "-D__MSDOS__",
            "-Dfar=",
            "-Dnear=",
            "-Dhuge=",
            "-D_seg=",
            "-Dinterrupt=",
            "-Dpascal=",
            "-Dcdecl=",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        flags.extend(self.variants[0].0.iter().map(|name| format!("-D{name}")));
        flags.extend(
            self.include_paths
                .iter()
                .map(|p| format!("-I{}", p.display())),
        );
        flags
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn utf16_edit_across_crlf() {
        let mut text = "a\r\n; 𝄞old!".to_string();
        update(&mut text,&json!([{"range":{"start":{"line":1,"character":4},"end":{"line":1,"character":7}},"text":"new"}])).unwrap();
        assert_eq!(text, "a\r\n; 𝄞new!");
    }
}
