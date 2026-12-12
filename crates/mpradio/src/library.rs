//! What a remote control can ask about tracks: browse and change the queue,
//! search the library, manage the playlists saved on the radio.
//!
//! One JSON request per write, then read the reply. `i` is any number the
//! remote picks: the reply repeats it, so a remote can tell its own reply from
//! another one's. A GATT value holds 512 bytes: lists come in pages, `next`
//! being the `from` of the following one (`null` at the end).
//!
//! ```text
//! {"i":1,"op":"queue","from":0}              tracks to play
//! {"i":2,"op":"search","q":"pink","from":0}  every word must be in the path; empty = all
//! {"i":3,"op":"lists","from":0}              playlists, as ["name",tracks]
//! {"i":4,"op":"list","name":"Car","from":0}  tracks of a playlist
//! {"i":5,"op":"play","lib":1,"id":7}         also next, add, remove
//! {"i":6,"op":"move","lib":1,"id":7,"after":3}   after null = to the front
//! {"i":7,"op":"shuffle"}                     also clear
//! {"i":8,"op":"listplay","name":"Car"}       also listqueue, listnew, listdelete
//! {"i":9,"op":"listadd","name":"Car","lib":1,"id":7}   also listremove
//! ```
//!
//! Tracks are `[id, "file name", "folder"]`. Ids are only valid for the library
//! (`lib`) they were listed with. Failures are `{"i":1,"error":"..."}`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::playlist::QueueOp;
use crate::state;
use crate::status::Queue;

/// Longest value of a GATT characteristic.
const REPLY_MAX: usize = 512;
const NAME_MAX: usize = 32;
const LISTS_MAX: usize = 100;
const LIST_TRACKS_MAX: usize = 2000;

#[derive(Debug, Deserialize)]
struct Request {
    #[serde(default)]
    i: u32,
    #[serde(flatten)]
    op: Op,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum Op {
    Queue { from: usize },
    Search { q: String, from: usize },
    Lists { from: usize },
    List { name: String, from: usize },
    Play { lib: u32, id: u32 },
    Next { lib: u32, id: u32 },
    Add { lib: u32, id: u32 },
    Remove { lib: u32, id: u32 },
    Move { lib: u32, id: u32, after: Option<u32> },
    Shuffle,
    Clear,
    ListPlay { name: String },
    ListQueue { name: String },
    ListNew { name: String },
    ListDelete { name: String },
    ListAdd { name: String, lib: u32, id: u32 },
    ListRemove { name: String, lib: u32, id: u32 },
}

/// Lower case without accents, so "perche" finds "Perché" (also when the
/// accent is a separate character, as macOS writes file names).
fn fold(s: &str) -> String {
    s.chars()
        .flat_map(char::to_lowercase)
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .map(|c| match c {
            'à'..='å' => 'a',
            'ç' => 'c',
            'è'..='ë' => 'e',
            'ì'..='ï' => 'i',
            'ñ' => 'n',
            'ò'..='ö' | 'ø' => 'o',
            'ù'..='ü' => 'u',
            'ý' | 'ÿ' => 'y',
            '’' => '\'',
            c => c,
        })
        .collect()
}

fn without_extension(path: &str) -> &str {
    match path.rsplit_once('.') {
        Some((stem, ext)) if !ext.contains('/') => stem,
        _ => path,
    }
}

fn cut(s: &str, max: usize) -> String {
    s.chars().filter(|c| !c.is_control()).take(max).collect()
}

fn entry(id: usize, path: &str) -> Value {
    let (folder, name) = without_extension(path).rsplit_once('/').unwrap_or(("", without_extension(path)));
    json!([id, cut(name, 64), cut(folder.rsplit('/').next().unwrap_or(""), 32)])
}

/// Add `items` (each with the cursor of the one after it) to `reply` while they fit.
fn page(mut reply: Value, items: impl Iterator<Item = (Option<usize>, Value)>) -> Value {
    // Room for the cursor, which is not known yet.
    let mut len = reply.to_string().len() + r#","items":[],"next":4294967295"#.len();
    let mut list: Vec<Value> = Vec::new();
    let mut next = None;
    for (after, item) in items {
        len += item.to_string().len() + 1;
        if len > REPLY_MAX {
            reply["next"] = json!(next);
            reply["items"] = list.into();
            return reply;
        }
        list.push(item);
        next = after;
    }
    reply["next"] = Value::Null;
    reply["items"] = list.into();
    reply
}

/// Page of a slice starting at `from`.
fn slice_page<T>(reply: Value, all: &[T], from: usize, show: impl Fn(&T) -> Value) -> Value {
    page(reply, all.iter().enumerate().skip(from).map(|(i, x)| (Some(i + 1), show(x))))
}

fn track(q: &Queue, lib: u32, id: u32) -> Result<String, String> {
    if lib != q.library {
        return Err("library changed".into());
    }
    q.files.get(id as usize).cloned().ok_or_else(|| "no such track".into())
}

/// The radio's side of the requests, and the playlists.
pub struct Remote {
    file: PathBuf,
    /// Tracks by path: they may be on a stick that is not plugged in now.
    lists: BTreeMap<String, Vec<String>>,
}

impl Remote {
    pub fn open(file: PathBuf) -> Self {
        let lists = state::read_json(&file).unwrap_or_default();
        Remote { file, lists }
    }

    /// Returns the reply and what the engine must do, if anything.
    pub fn handle(&mut self, request: &[u8], q: &Queue) -> (Vec<u8>, Option<QueueOp>) {
        let req: Request = match serde_json::from_slice(request) {
            Ok(r) => r,
            Err(e) => {
                let i = serde_json::from_slice::<Value>(request).ok().and_then(|v| v["i"].as_u64());
                let error = cut(&e.to_string(), 100);
                return (json!({"i": i.unwrap_or(0), "error": error}).to_string().into_bytes(), None);
            }
        };
        let (reply, op) = match self.run(req.op, req.i, q) {
            Ok(r) => r,
            Err(e) => (json!({"i": req.i, "error": e}), None),
        };
        (reply.to_string().into_bytes(), op)
    }

    fn run(&mut self, op: Op, i: u32, q: &Queue) -> Result<(Value, Option<QueueOp>), String> {
        let ok = json!({"i": i, "lib": q.library});
        let queue_op = match op {
            Op::Queue { from } => {
                let head = json!({
                    "i": i, "lib": q.library, "rev": q.rev, "total": q.queue.len(), "pinned": q.pinned,
                });
                let show = |id: &u32| entry(*id as usize, &q.files[*id as usize]);
                return Ok((slice_page(head, &q.queue, from, show), None));
            }
            Op::Search { q: text, from } => {
                let text = fold(&text);
                let words: Vec<&str> = text.split_whitespace().collect();
                // `next` is the library index to go on from: no need to count the matches.
                let found = q.files.iter().enumerate().skip(from).filter(|(_, f)| {
                    let f = if words.is_empty() { String::new() } else { fold(without_extension(f)) };
                    words.iter().all(|w| f.contains(w))
                });
                return Ok((page(ok, found.map(|(id, f)| (Some(id + 1), entry(id, f)))), None));
            }
            Op::Lists { from } => {
                let all: Vec<_> = self.lists.iter().collect();
                return Ok((slice_page(ok, &all, from, |(name, t)| json!([name, t.len()])), None));
            }
            Op::List { name, from } => {
                let present: Vec<usize> =
                    self.list(&name)?.iter().filter_map(|t| q.files.binary_search(t).ok()).collect();
                return Ok((slice_page(ok, &present, from, |&id| entry(id, &q.files[id])), None));
            }
            Op::Play { lib, id } => QueueOp::Play(track(q, lib, id)?),
            Op::Next { lib, id } => QueueOp::Next(track(q, lib, id)?),
            Op::Add { lib, id } => QueueOp::Add(vec![track(q, lib, id)?]),
            Op::Remove { lib, id } => QueueOp::Remove(track(q, lib, id)?),
            Op::Move { lib, id, after } => {
                QueueOp::MoveAfter(track(q, lib, id)?, after.map(|a| track(q, lib, a)).transpose()?)
            }
            Op::Shuffle => QueueOp::Shuffle,
            Op::Clear => QueueOp::Clear,
            Op::ListPlay { name } => QueueOp::PlayAll(self.playable(&name, q)?),
            Op::ListQueue { name } => QueueOp::Add(self.playable(&name, q)?),
            Op::ListNew { name } => {
                let name = name.trim().to_string();
                if name.is_empty() || name.chars().count() > NAME_MAX || name.chars().any(char::is_control) {
                    return Err(format!("invalid name (1 to {NAME_MAX} characters)"));
                }
                if self.lists.contains_key(&name) {
                    return Err("playlist already exists".into());
                }
                if self.lists.len() >= LISTS_MAX {
                    return Err("too many playlists".into());
                }
                self.edit(|l| {
                    l.insert(name, Vec::new());
                })?;
                return Ok((ok, None));
            }
            Op::ListDelete { name } => {
                self.list(&name)?;
                self.edit(|l| {
                    l.remove(&name);
                })?;
                return Ok((ok, None));
            }
            Op::ListAdd { name, lib, id } => {
                let t = track(q, lib, id)?;
                let list = self.list(&name)?;
                if list.contains(&t) {
                    return Err("already in the playlist".into());
                }
                if list.len() >= LIST_TRACKS_MAX {
                    return Err("playlist full".into());
                }
                self.edit(|l| l.entry(name).or_default().push(t))?;
                return Ok((ok, None));
            }
            Op::ListRemove { name, lib, id } => {
                let t = track(q, lib, id)?;
                self.list(&name)?;
                self.edit(|l| l.entry(name).or_default().retain(|x| *x != t))?;
                return Ok((ok, None));
            }
        };
        Ok((ok, Some(queue_op)))
    }

    fn list(&self, name: &str) -> Result<&Vec<String>, String> {
        self.lists.get(name).ok_or_else(|| "no such playlist".into())
    }

    /// Tracks of a playlist that are on the stick.
    fn playable(&self, name: &str, q: &Queue) -> Result<Vec<String>, String> {
        let tracks: Vec<String> =
            self.list(name)?.iter().filter(|t| q.files.binary_search(t).is_ok()).cloned().collect();
        if tracks.is_empty() { Err("no track of this playlist is on the stick".into()) } else { Ok(tracks) }
    }

    /// Change the playlists, on disk first: what the remote sees is saved.
    fn edit(&mut self, change: impl FnOnce(&mut BTreeMap<String, Vec<String>>)) -> Result<(), String> {
        let mut lists = self.lists.clone();
        change(&mut lists);
        let data = serde_json::to_vec(&lists).map_err(|e| e.to_string())?;
        state::write_atomic(&self.file, &data).map_err(|e| format!("save: {e}"))?;
        self.lists = lists;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn library(files: &[&str]) -> Queue {
        let mut files: Vec<String> = files.iter().map(|s| s.to_string()).collect();
        files.sort();
        let queue = (0..files.len() as u32).rev().collect();
        Queue { files: files.into(), library: 3, queue, pinned: 0, rev: 9 }
    }

    fn ask(r: &mut Remote, q: &Queue, req: Value) -> (Value, Option<QueueOp>) {
        let (reply, op) = r.handle(req.to_string().as_bytes(), q);
        assert!(reply.len() <= REPLY_MAX, "{} bytes", reply.len());
        (serde_json::from_slice(&reply).unwrap(), op)
    }

    /// Every item of a paged list.
    fn all(r: &mut Remote, q: &Queue, mut req: Value) -> Vec<Value> {
        let mut out = Vec::new();
        req["from"] = json!(0);
        loop {
            let (reply, _) = ask(r, q, req.clone());
            let items = reply["items"].as_array().unwrap_or_else(|| panic!("{reply}"));
            out.extend(items.iter().cloned());
            if reply["next"].is_null() {
                return out;
            }
            assert!(!items.is_empty(), "stuck at {req}");
            req["from"] = reply["next"].clone();
        }
    }

    fn remote(name: &str) -> Remote {
        let dir = std::env::temp_dir().join(format!("mpradio-lib-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Remote::open(dir.join("playlists.json"))
    }

    #[test]
    fn pages_hold_every_track_and_fit() {
        // Worst cases: long multi-byte names, characters JSON escapes.
        let names: Vec<String> =
            (0..300).map(|i| format!("{}/{i:03}{}.mp3", "漢\"".repeat(40), "\\\u{1}😀".repeat(i % 60))).collect();
        let q = library(&names.iter().map(String::as_str).collect::<Vec<_>>());
        let mut r = remote("pages");
        let ids: Vec<u64> =
            all(&mut r, &q, json!({"i": u32::MAX, "op": "queue"})).iter().map(|e| e[0].as_u64().unwrap()).collect();
        assert_eq!(ids, (0..300).rev().collect::<Vec<u64>>());
        assert_eq!(all(&mut r, &q, json!({"i": 1, "op": "search", "q": ""})).len(), 300);
    }

    #[test]
    fn searches_words_without_case_or_accents() {
        let q = library(&["Mina/Perché.mp3", "Pink Floyd/Animals/Dogs.flac", "Pink/So What.mp3", "x/Cafe\u{301}.ogg"]);
        let mut r = remote("search");
        let mut find = |s: &str| all(&mut r, &q, json!({"i": 1, "op": "search", "q": s}));
        assert_eq!(find("PERCHE"), [json!([0, "Perché", "Mina"])]);
        assert_eq!(find("dogs pink"), [json!([1, "Dogs", "Animals"])]);
        assert_eq!(find("pink").len(), 2);
        assert_eq!(find("café").len(), 1);
        assert_eq!(find("mp3").len(), 0, "the extension is not searched");
    }

    #[test]
    fn queue_requests_become_engine_operations() {
        let q = library(&["a.mp3", "b.mp3"]);
        let mut r = remote("ops");
        let (_, op) = ask(&mut r, &q, json!({"i": 1, "op": "play", "lib": 3, "id": 1}));
        assert_eq!(op, Some(QueueOp::Play("b.mp3".into())));
        let (_, op) = ask(&mut r, &q, json!({"i": 1, "op": "move", "lib": 3, "id": 1, "after": null}));
        assert_eq!(op, Some(QueueOp::MoveAfter("b.mp3".into(), None)));
        let (reply, op) = ask(&mut r, &q, json!({"i": 7, "op": "play", "lib": 2, "id": 1}));
        assert_eq!((reply, op), (json!({"i": 7, "error": "library changed"}), None));
        for bad in [json!({"i": 5, "op": "play", "lib": 3, "id": 2}), json!({"i": 5, "op": "format"})] {
            let (reply, op) = ask(&mut r, &q, bad);
            assert!(reply["i"] == 5 && reply["error"].is_string() && op.is_none(), "{reply}");
        }
        assert!(r.handle(b"garbage", &q).0.starts_with(b"{"));
    }

    #[test]
    fn playlists_are_saved() {
        let q = library(&["a.mp3", "b.mp3", "c.mp3"]);
        let mut r = remote("lists");
        let name = "Viaggio \"1\"";
        ask(&mut r, &q, json!({"i": 1, "op": "listnew", "name": name}));
        assert!(ask(&mut r, &q, json!({"i": 1, "op": "listnew", "name": name})).0["error"].is_string());
        assert!(ask(&mut r, &q, json!({"i": 1, "op": "listnew", "name": " "})).0["error"].is_string());
        assert!(ask(&mut r, &q, json!({"i": 1, "op": "listplay", "name": name})).0["error"].is_string());
        for id in [2, 0, 1] {
            ask(&mut r, &q, json!({"i": 1, "op": "listadd", "name": name, "lib": 3, "id": id}));
        }
        ask(&mut r, &q, json!({"i": 1, "op": "listremove", "name": name, "lib": 3, "id": 0}));

        let mut r = Remote::open(r.file.clone());
        assert_eq!(all(&mut r, &q, json!({"i": 1, "op": "lists"})), [json!([name, 2])]);
        let (_, op) = ask(&mut r, &q, json!({"i": 1, "op": "listplay", "name": name}));
        assert_eq!(op, Some(QueueOp::PlayAll(vec!["c.mp3".into(), "b.mp3".into()])));
        // On another stick only what is there shows up, but nothing is forgotten.
        let other = library(&["b.mp3"]);
        assert_eq!(all(&mut r, &other, json!({"i": 1, "op": "list", "name": name})), [json!([0, "b", ""])]);
        ask(&mut r, &q, json!({"i": 1, "op": "listdelete", "name": name}));
        assert!(Remote::open(r.file.clone()).lists.is_empty());
    }
}
