//! The live document plus everything derived from it: compiled scenes, layout,
//! renderer caches, undo history, selection. Shared by the window and headless MCP.

use anyhow::Result;
use pen::doc::Undo;
use pen::layout::{compute_bounds, layout, Affine};
use pen::imports::Imports;
use pen::scene::{compile_root_with, graft, Kind, Rect, RootScene};
use pen::vars::Vars;
use pen::{Document, NodeId};
use render::Renderer;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, SystemTime};

pub struct Engine {
    pub doc: Document,
    pub vars: Vars,
    pub scenes: HashMap<NodeId, RootScene>,
    pub renderer: Renderer,
    dirty: HashSet<NodeId>,
    dirty_all: bool,
    pub undo: Vec<Vec<Undo>>,
    pub redo: Vec<Vec<Undo>>,
    /// Selected node keys (ids or instance paths).
    pub selection: Vec<String>,
    pub js: Option<crate::api::Js>,
    /// Snippets of failed execute calls, by editId.
    pub failed: HashMap<String, String>,
    pub next_edit: u32,
    /// Modification time of the file as we last wrote or read it.
    pub disk_mtime: Option<SystemTime>,
    /// Path nodes created by the last execute call, for the window to draw in.
    pub fresh_paths: Vec<String>,
    /// Nodes the last execute call read, for the window to scan.
    pub fresh_reads: Vec<String>,
    /// Top-level nodes the last execute call changed or read.
    pub touched_roots: Vec<String>,
    /// Components and variables from files listed in the document's `imports`.
    pub imports: Imports,
    scripts: Option<crate::scripts::Scripts>,
    /// Script failures since the last execute call reported them.
    pub script_errors: Vec<String>,
    /// Why the document can't be changed (outside `STUDY_WRITABLE`), if it can't.
    pub read_only: Option<String>,
    /// Set when `open` created the file, until a host is told (`STUDY_EVENTS`).
    pub created: bool,
    /// Size and SHA-256 of the last save, until a host is told.
    pub saved: Option<Saved>,
}

/// What a save wrote, so a host can check it loads the same bytes.
pub struct Saved {
    pub size: u64,
    pub sha256: String,
}

impl Saved {
    fn of(text: &str) -> Saved {
        use sha2::{Digest, Sha256};
        let hash = Sha256::digest(text.as_bytes());
        Saved { size: text.len() as u64, sha256: hash.iter().map(|b| format!("{b:02x}")).collect() }
    }
}

impl Engine {
    pub fn new(doc: Document) -> Engine {
        let mut renderer = Renderer::new();
        if let Some(dir) = doc.path.as_ref().and_then(|p| p.parent()) {
            renderer.base_dir = dir.to_path_buf();
        }
        let disk_mtime = doc.path.as_ref().and_then(|p| mtime(p));
        let read_only = doc.path.as_deref().and_then(pen::access::read_only_reason);
        let imports = Imports::load(&doc);
        let mut e = Engine {
            read_only,
            created: false,
            saved: None,
            vars: vars_for(&doc, &imports),
            doc,
            scenes: HashMap::new(),
            renderer,
            dirty: HashSet::new(),
            dirty_all: true,
            undo: Vec::new(),
            redo: Vec::new(),
            selection: Vec::new(),
            js: None,
            failed: HashMap::new(),
            next_edit: 1,
            disk_mtime,
            fresh_paths: Vec::new(),
            fresh_reads: Vec::new(),
            touched_roots: Vec::new(),
            imports,
            scripts: None,
            script_errors: Vec::new(),
        };
        e.refresh();
        e
    }

    pub fn open(path: &Path) -> Result<Engine> {
        pen::access::check_read(path).map_err(|e| anyhow::anyhow!(e))?;
        let path = pen::access::resolve(path).unwrap_or_else(|_| path.to_path_buf());
        if path.exists() {
            // Taken before reading, so a write that lands while we parse still counts as a change.
            let read_at = mtime(&path);
            let mut e = Engine::new(Document::load(&path)?);
            e.disk_mtime = read_at;
            return Ok(e);
        }
        let mut d = Document::default();
        d.path = Some(path.clone());
        d.format.trailing_newline = false;
        let text = d.save()?;
        let mut e = Engine::new(d);
        e.created = true;
        e.saved = Some(Saved::of(&text));
        Ok(e)
    }

    pub fn path(&self) -> Option<&Path> {
        self.doc.path.as_deref()
    }

    /// Recompiles and lays out whatever the document changes touched. Returns true if anything changed.
    pub fn refresh(&mut self) -> bool {
        let ch = self.doc.take_changes();
        if ch.variables {
            self.vars = vars_for(&self.doc, &self.imports);
            self.dirty_all = true;
        }
        for n in ch.nodes {
            let root = self.doc.root_of(n);
            self.dirty.insert(root);
            // Edits inside a component re-render every root that instances it.
            let mut cur = Some(n);
            while let Some(c) = cur {
                if self.doc.node(c).is_reusable() {
                    for (r, s) in &self.scenes {
                        if s.uses.contains(&c) {
                            self.dirty.insert(*r);
                        }
                    }
                }
                cur = self.doc.node(c).parent;
            }
        }
        let roots: HashSet<NodeId> = self.doc.roots.iter().copied().collect();
        let before = self.scenes.len();
        self.scenes.retain(|k, _| roots.contains(k));
        let mut changed = before != self.scenes.len();
        for r in &self.doc.roots {
            if !self.scenes.contains_key(r) {
                self.dirty.insert(*r);
            }
        }
        if self.dirty_all {
            self.dirty.extend(roots.iter().copied());
            self.dirty_all = false;
        }
        let dirty: Vec<NodeId> = self.dirty.drain().filter(|r| roots.contains(r)).collect();
        for r in dirty {
            let mut s = compile_root_with(&self.doc, &self.vars, r, Some(&self.imports));
            layout(&mut s, &mut self.renderer.text);
            self.run_scripts(&mut s);
            compute_bounds(&mut s);
            self.scenes.insert(r, s);
            changed = true;
        }
        changed
    }

    /// Re-runs layout everywhere (after fonts arrive).
    pub fn relayout_all(&mut self) {
        for s in self.scenes.values_mut() {
            layout(s, &mut self.renderer.text);
            compute_bounds(s);
        }
    }

    /// Collects background loads. Returns true if a redraw is needed.
    pub fn poll_assets(&mut self) -> bool {
        let (fonts, any) = self.renderer.poll();
        if fonts {
            self.relayout_all();
        }
        any
    }

    /// Blocks until fonts/icons/images are loaded and layout is final (headless use).
    pub fn settle(&mut self) {
        self.refresh();
        for _ in 0..4 {
            if !self.renderer.has_pending() {
                break;
            }
            if self.renderer.wait_for_assets(Duration::from_secs(30)) {
                self.relayout_all();
            }
        }
    }

    pub fn ordered_scenes(&self) -> Vec<&RootScene> {
        self.doc.roots.iter().filter_map(|r| self.scenes.get(r)).collect()
    }

    /// Scene and index for a node id or instance path.
    pub fn locate(&self, key: &str) -> Option<(&RootScene, u32)> {
        let first = key.split('/').next()?;
        let n = self.doc.find(first)?;
        if !self.doc.node(n).attached {
            return None;
        }
        let scene = self.scenes.get(&self.doc.root_of(n))?;
        let i = if key.contains('/') { scene.lookup(key, &self.doc)? } else { scene.lookup_node(n)? };
        Some((scene, i))
    }

    /// Absolute (document-space) box of a node, ignoring rotation.
    pub fn abs_rect(&self, key: &str) -> Option<Rect> {
        let (s, i) = self.locate(key)?;
        Some(s.abs_rect(i))
    }

    /// Union of all root bounds.
    pub fn doc_bounds(&self) -> Option<Rect> {
        self.ordered_scenes().iter().filter_map(|s| s.bounds.first().copied()).filter(|b| b.w >= 0.0).reduce(|a, b| a.union(&b))
    }

    /// Deepest enabled node under a document-space point.
    pub fn hit_test(&self, x: f32, y: f32) -> Option<String> {
        self.ordered_scenes().iter().rev().find_map(|s| s.hit(x, y).map(|i| s.nodes[i as usize].key().to_string()))
    }

    /// Absolute transform of a node's own coordinate space.
    pub fn node_transform(&self, key: &str) -> Option<(Affine, f32, f32)> {
        let (s, i) = self.locate(key)?;
        Some(s.transform(i))
    }

    /// Writes the document to its file, unless something else has changed the file since we read
    /// or wrote it: our copy is stale then, and writing it would lose what's in the newer one.
    pub fn save(&mut self) -> Result<()> {
        let Some(path) = self.path() else { return Ok(()) };
        if let Some(why) = &self.read_only {
            return Err(anyhow::anyhow!("{why}"));
        }
        if mtime(path).is_some_and(|t| Some(t) != self.disk_mtime) {
            return Err(anyhow::anyhow!(
                "{} changed on disk since study last read it, so it was not overwritten. These changes are not saved: study reloads the file first, then make them again.",
                path.display()
            ));
        }
        let text = self.doc.save()?;
        self.saved = Some(Saved::of(&text));
        self.disk_mtime = self.path().and_then(mtime);
        Ok(())
    }

    /// Writes the document to a new path and continues editing it there.
    pub fn save_as(&mut self, path: &Path) -> Result<()> {
        let text = self.doc.save_as(path)?;
        self.saved = Some(Saved::of(&text));
        self.read_only = None;
        if let Some(dir) = path.parent() {
            self.renderer.base_dir = dir.to_path_buf();
        }
        self.disk_mtime = mtime(path);
        Ok(())
    }

    /// Re-reads the file if it changed on disk behind our back, or just its imports if only they
    /// changed (keeping the undo history). Shader files that changed are read again too. Returns
    /// true if anything was reloaded.
    pub fn reload_if_changed(&mut self) -> bool {
        let shaders = self.renderer.reload_changed_shaders();
        self.reload_doc_if_changed() || shaders
    }

    fn reload_doc_if_changed(&mut self) -> bool {
        let Some(path) = self.path().map(Path::to_path_buf) else { return false };
        let now = mtime(&path);
        if now.is_none() || now == self.disk_mtime {
            if !self.imports.changed_on_disk() {
                return false;
            }
            self.imports = Imports::load(&self.doc);
            self.vars = vars_for(&self.doc, &self.imports);
            self.dirty_all = true;
            self.refresh();
            return true;
        }
        match Document::load(&path) {
            Ok(doc) => {
                // Only a version that loaded counts as read: a half-written file is tried again.
                self.disk_mtime = now;
                self.doc = doc;
                self.imports = Imports::load(&self.doc);
                self.vars = vars_for(&self.doc, &self.imports);
                self.scenes.clear();
                self.dirty_all = true;
                self.undo.clear();
                self.redo.clear();
                self.refresh();
                true
            }
            Err(_) => false,
        }
    }

    pub fn undo(&mut self) -> bool {
        let Some(log) = self.undo.pop() else { return false };
        let redo = self.doc.undo(log);
        self.redo.push(redo);
        self.after_history();
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(log) = self.redo.pop() else { return false };
        let undo = self.doc.undo(log);
        self.undo.push(undo);
        self.after_history();
        true
    }

    fn after_history(&mut self) {
        self.vars = vars_for(&self.doc, &self.imports);
        self.refresh();
        let _ = self.save();
    }

    pub fn new_edit_id(&mut self) -> String {
        let id = format!("e{}", self.next_edit);
        self.next_edit += 1;
        id
    }
}

pub fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

impl Engine {
    /// Drops selected keys that no longer resolve to a node.
    pub fn prune_selection(&mut self) {
        let keep: Vec<String> = self.selection.iter().filter(|k| self.locate(k).is_some()).cloned().collect();
        self.selection = keep;
    }
}

fn vars_for(doc: &Document, imports: &Imports) -> Vars {
    let mut v = Vars::new(doc);
    v.add_imported(&imports.variables);
    v
}

impl Engine {
    /// Runs `script` nodes in a laid-out scene and grafts their output in as children.
    fn run_scripts(&mut self, s: &mut RootScene) {
        let jobs: Vec<(u32, std::sync::Arc<str>, std::sync::Arc<serde_json::Map<String, serde_json::Value>>, f32, f32)> = s
            .nodes
            .iter()
            .enumerate()
            .filter_map(|(i, n)| match &n.kind {
                Kind::Script { uri, inputs, .. } if n.enabled => Some((i as u32, uri.clone(), inputs.clone(), n.rect.w, n.rect.h)),
                _ => None,
            })
            .collect();
        if jobs.is_empty() {
            return;
        }
        if self.scripts.is_none() {
            self.scripts = crate::scripts::Scripts::new();
        }
        let Some(runner) = self.scripts.as_mut() else { return };
        let base = self.doc.path.as_deref().and_then(Path::parent).map(Path::to_path_buf).unwrap_or_default();
        for (i, uri, inputs, w, h) in jobs {
            match runner.run(&base.join(&*uri), w, h, &inputs) {
                Ok(nodes) => graft(s, &self.doc, &self.vars, Some(&self.imports), i, &nodes),
                Err(e) => {
                    s.nodes[i as usize].kind = Kind::Missing;
                    if !self.script_errors.contains(&e) {
                        self.script_errors.push(e);
                    }
                }
            }
        }
        layout(s, &mut self.renderer.text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn write(path: &Path, text: &str, at: SystemTime) {
        std::fs::write(path, text).unwrap();
        std::fs::File::options().write(true).open(path).unwrap().set_modified(at).unwrap();
    }

    #[test]
    fn never_overwrites_a_newer_file_with_a_stale_document() {
        let dir = std::env::temp_dir().join(format!("study-stale-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("doc.pen");
        let t0 = SystemTime::now() - Duration::from_secs(60);
        let with = |id: &str| format!(r#"{{"version":"2.6","children":[{{"type":"frame","id":"{id}"}}]}}"#);
        let on_disk = || std::fs::read_to_string(&file).unwrap();
        write(&file, &with("first"), t0);
        let mut e = Engine::open(&file).unwrap();
        e.save().unwrap();
        e.save().unwrap();

        // Someone else writes a newer version: neither saving nor undo may clobber it.
        write(&file, &with("theirs"), t0 + Duration::from_secs(10));
        assert!(e.save().unwrap_err().to_string().contains("changed on disk"));
        e.undo.push(Vec::new());
        e.undo();
        assert_eq!(on_disk(), with("theirs"));

        // A half-written file doesn't count as read: it's tried again, even at the same timestamp.
        write(&file, r#"{"version":"2.6","chil"#, t0 + Duration::from_secs(20));
        assert!(!e.reload_if_changed());
        assert!(e.save().is_err());
        write(&file, &with("finished"), t0 + Duration::from_secs(20));
        assert!(e.reload_if_changed());
        assert!(e.doc.find("finished").is_some());
        e.save().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reloads_changed_imports_without_reloading_the_document() {
        let dir = std::env::temp_dir().join(format!("study-imports-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (doc, kit) = (dir.join("doc.pen"), dir.join("kit.pen"));
        let t0 = SystemTime::now() - Duration::from_secs(60);
        let kit_with = |color: &str| format!(r#"{{"version":"2.6","variables":{{"accent":{{"type":"color","value":"{color}"}}}},"children":[]}}"#);
        write(&kit, &kit_with("#ff0000"), t0);
        write(&doc, r#"{"version":"2.6","imports":{"kit":"kit.pen"},"children":[]}"#, t0);

        let mut e = Engine::open(&doc).unwrap();
        e.refresh();
        let accent = |e: &Engine| e.imports.variables["kit:accent"]["value"].clone();
        assert_eq!(accent(&e), "#ff0000");
        e.undo.push(Vec::new());
        assert!(!e.reload_if_changed(), "nothing changed yet");

        write(&kit, &kit_with("#00ff00"), t0 + Duration::from_secs(10));
        assert!(e.reload_if_changed());
        assert_eq!(accent(&e), "#00ff00");
        assert_eq!(e.undo.len(), 1, "an imports-only reload keeps the undo history");
        assert!(!e.reload_if_changed(), "the new mtime is recorded");

        // A missing import that appears later is picked up too.
        std::fs::remove_file(&kit).unwrap();
        assert!(e.reload_if_changed());
        assert!(e.imports.variables.is_empty());
        write(&kit, &kit_with("#0000ff"), t0 + Duration::from_secs(20));
        assert!(e.reload_if_changed());
        assert_eq!(accent(&e), "#0000ff");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
