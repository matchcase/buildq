use crate::{cli, config::Settings, error::*, fs::Dir};
use serde::{Deserialize, Deserializer, de::Visitor};
use serde_json::{Value, json};
use std::{
    cmp::{Ordering, Reverse},
    collections::BinaryHeap,
    ffi::{OsStr, OsString},
    io::{self, Write},
    os::unix::ffi::{OsStrExt, OsStringExt},
    time::{SystemTime, UNIX_EPOCH},
};

pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}
pub fn age(s: f64) -> String {
    let s = s as u64;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, s / 60 % 60),
    }
}

// JSON's byte visitor preserves lone UTF-16 escapes as WTF-8. Only accept
// Python filesystem escapes, and keep literal backslash-u sequences distinct.
#[derive(Debug, Clone)]
pub struct Word(pub OsString);
impl AsRef<OsStr> for Word {
    fn as_ref(&self) -> &OsStr {
        &self.0
    }
}
impl<'de> Deserialize<'de> for Word {
    fn deserialize<D: Deserializer<'de>>(de: D) -> std::result::Result<Self, D::Error> {
        struct Bytes;
        impl Visitor<'_> for Bytes {
            type Value = Word;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a filesystem string")
            }
            fn visit_bytes<E: serde::de::Error>(
                self,
                mut b: &[u8],
            ) -> std::result::Result<Word, E> {
                let mut result = Vec::new();
                while let Err(e) = std::str::from_utf8(b) {
                    result.extend_from_slice(&b[..e.valid_up_to()]);
                    b = &b[e.valid_up_to()..];
                    if let [0xed, a @ 0xb2..=0xb3, c @ 0x80..=0xbf, rest @ ..] = b {
                        result.push((a & 3) << 6 | c & 63);
                        b = rest;
                    } else {
                        return Err(E::custom("invalid byte escape"));
                    }
                }
                result.extend_from_slice(b);
                if result.contains(&0) {
                    return Err(E::custom("NUL in string"));
                }
                Ok(Word(OsString::from_vec(result)))
            }
        }
        de.deserialize_bytes(Bytes)
    }
}
pub fn encoded(s: &OsStr) -> String {
    let mut out = String::from("\"");
    for part in s.as_bytes().utf8_chunks() {
        let v = serde_json::to_string(part.valid()).unwrap();
        out.push_str(&v[1..v.len() - 1]);
        for byte in part.invalid() {
            out.push_str(&format!("\\udc{byte:02x}"))
        }
    }
    out.push('"');
    out
}
pub fn array(a: &[OsString]) -> String {
    format!(
        "[{}]",
        a.iter().map(|x| encoded(x)).collect::<Vec<_>>().join(",")
    )
}
pub fn public(row: &mut Value, k: &str, w: &OsStr) {
    row[k] = json!(w.to_string_lossy());
    if w.to_str().is_none() {
        row[format!("{k}_bytes")] = json!(w.as_bytes())
    }
}
pub fn arguments(row: &mut Value, k: &str, a: &[Word]) {
    row[k] = json!(a.iter().map(|x| x.0.to_string_lossy()).collect::<Vec<_>>());
    if a.iter().any(|x| x.0.to_str().is_none()) {
        row[format!("{k}_bytes")] = json!(a.iter().map(|x| x.0.as_bytes()).collect::<Vec<_>>())
    }
}
#[derive(Debug, Default, Clone, Copy)]
pub struct RuntimeStats {
    pub survivors: u32,
    pub gated_seconds: f64,
    pub peak_temp_c: Option<f64>,
    pub pause_count: u32,
    pub paused_seconds: f64,
    pub disk_delta_mb: Option<f64>,
}
#[derive(Deserialize)]
struct EndRecord {
    id: u128,
    command: Vec<Word>,
    directory: Word,
    queued: Option<f64>,
    started: Option<f64>,
    ended: f64,
    exit: u8,
    outcome: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    survivors: u32,
    #[serde(default)]
    gated_seconds: f64,
    #[serde(default)]
    peak_temp_c: Option<f64>,
    #[serde(default)]
    pause_count: u32,
    #[serde(default)]
    paused_seconds: f64,
    #[serde(default)]
    disk_delta_mb: Option<f64>,
    #[serde(default)]
    output_truncated: bool,
}
impl EndRecord {
    fn view(&self) -> Value {
        let mut v = json!({"id":self.id,"queued":self.queued,"started":self.started,"ended":self.ended,"exit":self.exit,"outcome":self.outcome});
        arguments(&mut v, "command", &self.command);
        public(&mut v, "directory", &self.directory.0);
        if let Some(n) = &self.name {
            v["name"] = json!(n)
        }
        if self.survivors > 0 {
            v["survivors"] = json!(self.survivors)
        }
        if self.gated_seconds > 0.0 {
            v["gated_seconds"] = json!((self.gated_seconds * 1000.0).round() / 1000.0)
        }
        if let Some(t) = self.peak_temp_c {
            v["peak_temp_c"] = json!((t * 10.0).round() / 10.0)
        }
        if self.pause_count > 0 {
            v["pause_count"] = json!(self.pause_count)
        }
        if self.paused_seconds > 0.0 {
            v["paused_seconds"] = json!((self.paused_seconds * 100.0).round() / 100.0)
        }
        if let Some(mb) = self.disk_delta_mb {
            v["disk_delta_mb"] = json!((mb * 10.0).round() / 10.0)
        }
        if self.output_truncated {
            v["output_truncated"] = json!(true)
        }
        v
    }
}
pub struct Completion<'a> {
    pub id: u128,
    pub command: &'a [OsString],
    pub directory: &'a OsStr,
    pub queued: f64,
    pub started: Option<f64>,
    pub exit: u8,
    pub outcome: &'a str,
    pub name: Option<&'a str>,
    pub stats: RuntimeStats,
    pub truncated: bool,
}
impl Completion<'_> {
    pub fn write(&self, lane: &Dir, stem: &str) -> io::Result<()> {
        match lane.mkdir("logs") {
            Ok(()) => lane.sync()?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        let dir = lane.dir("logs", false)?;
        let mut v = json!({"queued":self.queued,"started":self.started,"ended":now(),"exit":self.exit,"outcome":self.outcome});
        if let Some(n) = self.name {
            v["name"] = json!(n)
        }
        if self.stats.survivors > 0 {
            v["survivors"] = json!(self.stats.survivors)
        }
        if self.stats.gated_seconds > 0.0 {
            v["gated_seconds"] = json!((self.stats.gated_seconds * 1000.0).round() / 1000.0)
        }
        if let Some(t) = self.stats.peak_temp_c {
            v["peak_temp_c"] = json!((t * 10.0).round() / 10.0)
        }
        if self.stats.pause_count > 0 {
            v["pause_count"] = json!(self.stats.pause_count)
        }
        if self.stats.paused_seconds > 0.0 {
            v["paused_seconds"] = json!((self.stats.paused_seconds * 100.0).round() / 100.0)
        }
        if let Some(mb) = self.stats.disk_delta_mb {
            v["disk_delta_mb"] = json!((mb * 10.0).round() / 10.0)
        }
        if self.truncated {
            v["output_truncated"] = json!(true)
        }
        let mut s = v.to_string();
        s.pop();
        s.push_str(&format!(
            ",\"id\":{},\"command\":{},\"directory\":{}}}\n",
            self.id,
            array(self.command),
            encoded(self.directory)
        ));
        dir.atomic(&format!("{stem}.json"), s.as_bytes())
    }
}
struct Item(EndRecord, OsString);
impl Ord for Item {
    fn cmp(&self, o: &Self) -> Ordering {
        self.0.ended.total_cmp(&o.0.ended).then(self.1.cmp(&o.1))
    }
}
impl PartialOrd for Item {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl PartialEq for Item {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o).is_eq()
    }
}
impl Eq for Item {}
pub fn show(settings: &Settings, lane: &str, last: Option<usize>, json: bool) -> Result<u8> {
    let mut heap = BinaryHeap::new();
    let mut status = 0;
    match Dir::open(&settings.path(lane), false).and_then(|d| d.dir("logs", false)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
        Ok(d) => {
            for n in d
                .names()?
                .into_iter()
                .filter(|x| x.as_bytes().ends_with(b".json"))
            {
                let item = d
                    .read(&n)
                    .map_err(Error::from)
                    .and_then(|f| Ok(serde_json::from_reader(f)?));
                match item {
                    Ok(r) => {
                        heap.push(Reverse(Item(r, n)));
                        if last.is_some_and(|l| heap.len() > l) {
                            heap.pop();
                        }
                    }
                    Err(e) => {
                        warn(format!("skipping {n:?}: {}", e.1));
                        status = 1
                    }
                }
            }
        }
    }
    let items = heap.into_sorted_vec();
    if json {
        let rows: Vec<_> = items.iter().map(|Reverse(Item(r, _))| r.view()).collect();
        writeln!(io::stdout(), "{}", serde_json::to_string(&rows)?)?
    } else {
        for Reverse(Item(r, _)) in items {
            let wait = r
                .queued
                .map(|q| age((r.started.unwrap_or(r.ended) - q - r.gated_seconds).max(0.0)))
                .unwrap_or_else(|| "-".into());
            let gated = if r.gated_seconds >= 0.5 {
                format!(" gated {}", age(r.gated_seconds))
            } else {
                String::new()
            };
            let run = r
                .started
                .map(|s| age((r.ended - s).max(0.0)))
                .unwrap_or_else(|| "-".into());
            let label = r
                .name
                .as_deref()
                .map(|s| format!("[{}] ", cli::safe(s)))
                .unwrap_or_default();
            let mut tail = String::new();
            if let Some(t) = r.peak_temp_c {
                tail.push_str(&format!("  peak={t:.1}C"));
            }
            if r.pause_count > 0 {
                tail.push_str(&format!(
                    "  paused={}x/{}",
                    r.pause_count,
                    age(r.paused_seconds)
                ));
            }
            if r.survivors > 0 {
                tail.push_str(&format!("  survivors={}", r.survivors));
            }
            writeln!(
                io::stdout(),
                "#{} {} exit {}  wait {wait}{gated} run {run}  {label}{}  in {}{tail}",
                r.id,
                cli::safe(&r.outcome),
                r.exit,
                cli::command(&r.command, 140),
                cli::safe(&r.directory.0.to_string_lossy())
            )?
        }
    }
    Ok(status)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn roundtrip() {
        let s =
            OsString::from_vec([b"\\udcff\n".as_slice(), &(1..=255).collect::<Vec<u8>>()].concat());
        assert_eq!(serde_json::from_str::<Word>(&encoded(&s)).unwrap().0, s)
    }
    #[test]
    fn durations() {
        for (s, v) in [
            (0, "0s"),
            (59, "59s"),
            (60, "1m00s"),
            (3599, "59m59s"),
            (3600, "1h00m"),
        ] {
            assert_eq!(age(s as f64), v)
        }
    }
}
