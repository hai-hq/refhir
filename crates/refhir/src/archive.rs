//! The format of a tenant archive: everything one tenant holds, in one file that says whether it is
//! whole. `docs/tenant-archive.md` describes it for whoever reads one without ReFHIR; keep the two
//! the same.
//!
//! An archive is gzip over JSON lines. The first line is the [`Manifest`], the last a trailer with
//! the count of each kind and the SHA-256 of every byte before it, so one that was cut short or
//! changed is told from a whole one. Between them come the versions of every resource, the `Binary`
//! content that was in the object store, and the audit trail, in that order. A resource is carried
//! as the text it was stored as, and never parsed and written again.

use std::borrow::Cow;
use std::io::{self, BufRead, BufReader, Read, Write};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use refhir_persistence::{AuditRow, ChainedRow};
use refhir_postgres::ArchivedDocument;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

pub const FORMAT: &str = "refhir-tenant-archive";
/// The version of the format this release writes, and the only one it reads.
pub const VERSION: u64 = 1;

/// How much of an object one line carries.
const PART_BYTES: usize = 1024 * 1024;
/// The longest line that is read. A resource is no longer than a request may be, far below this; a
/// file that is not an archive need not have any line break in it.
const MAX_LINE_BYTES: u64 = 512 * 1024 * 1024;

/// The first line: what the archive is of, and what a load needs beside the lines after it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub kind: String,
    pub format: String,
    pub version: u64,
    /// The name the tenant had.
    pub tenant: String,
    /// The ReFHIR that wrote the archive.
    pub refhir_version: String,
    /// The moment the archive shows, ISO 8601, UTC.
    pub taken_at: String,
    /// `4.0.1` for R4.
    pub fhir_version: String,
    /// The newest version id the tenant had given out.
    pub last_version_id: String,
    /// What the tenant was created with, as the admin API takes it. No secret is among it.
    pub settings: Value,
    /// The packages the tenant had in force, as `name@version`.
    pub packages: Vec<String>,
}

/// How many of each kind an archive holds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    /// Versions of resources, deletions included.
    pub documents: u64,
    /// Files of `Binary` resources that were in the object store, each once.
    pub objects: u64,
    pub audit_rows: u64,
}

#[derive(Serialize)]
struct ObjectLine<'a> {
    kind: &'static str,
    sha256: &'a str,
    offset: u64,
    last: bool,
    data: String,
}

/// The last line. Its counts are not a flattened [`Counts`]: serde cannot read a number through that
/// when `serde_json` keeps numbers as they were written.
#[derive(Serialize, Deserialize)]
struct TrailerLine {
    kind: String,
    documents: u64,
    objects: u64,
    audit_rows: u64,
    sha256: String,
}

#[derive(Serialize)]
struct AuditLine<'a> {
    kind: &'static str,
    time_ms: u64,
    request_id: &'a str,
    source: &'a str,
    action: &'a str,
    subtype: &'a str,
    outcome: u8,
    status: u16,
    principal: &'a str,
    client_id: Option<&'a str>,
    user: Option<&'a str>,
    fhir_user: Option<&'a str>,
    remote_ip: Option<&'a str>,
    resource_type: Option<&'a str>,
    resource_id: Option<&'a str>,
    patient: Option<&'a str>,
    query: Option<&'a str>,
    detail: Option<&'a str>,
    prev_hash: Option<String>,
    hash: Option<String>,
}

/// Writes an archive to `out` as it is given the parts, in the order of [`Reader`].
pub struct Writer<W: Write> {
    out: flate2::write::GzEncoder<W>,
    hash: Sha256,
    counts: Counts,
}

impl<W: Write> Writer<W> {
    pub fn new(out: W, manifest: &Manifest) -> io::Result<Self> {
        let mut writer = Self {
            out: flate2::write::GzEncoder::new(out, flate2::Compression::default()),
            hash: Sha256::new(),
            counts: Counts::default(),
        };
        writer.line(&serde_json::to_string(manifest)?)?;
        Ok(writer)
    }

    fn line(&mut self, text: &str) -> io::Result<()> {
        self.hash.update(text.as_bytes());
        self.hash.update(b"\n");
        self.out.write_all(text.as_bytes())?;
        self.out.write_all(b"\n")
    }

    pub fn document(&mut self, document: &ArchivedDocument) -> io::Result<()> {
        let json = document.json.as_deref().map(on_one_line);
        let text = |text: &str| serde_json::to_string(text);
        let or_null = |text: Option<String>| text.unwrap_or_else(|| "null".into());
        let updated = json.as_deref().and_then(last_updated);
        let mut line = format!(
            "{{\"kind\":\"document\",\"resource_type\":{},\"id\":{},\"version_id\":\"{}\",\
             \"previous_version_id\":{},\"last_updated\":{},\"deleted\":{},\"resource\":",
            text(&document.resource_type)?,
            text(&document.id)?,
            document.version,
            or_null(document.previous.map(|previous| format!("\"{previous}\""))),
            or_null(updated.map(|updated| text(&updated)).transpose()?),
            json.is_none(),
        );
        line.push_str(json.as_deref().unwrap_or("null"));
        line.push('}');
        self.counts.documents += 1;
        self.line(&line)
    }

    /// The content whose SHA-256 is `sha256`, read from `content`. Fails if it is not that.
    pub fn object(&mut self, sha256: &str, content: &mut dyn Read) -> io::Result<()> {
        let mut hash = Sha256::new();
        let mut offset = 0u64;
        let mut part = Vec::with_capacity(PART_BYTES);
        content.take(PART_BYTES as u64).read_to_end(&mut part)?;
        loop {
            hash.update(&part);
            let mut next = Vec::with_capacity(PART_BYTES);
            if part.len() == PART_BYTES {
                content.take(PART_BYTES as u64).read_to_end(&mut next)?;
            }
            let line = ObjectLine {
                kind: "object",
                sha256,
                offset,
                last: next.is_empty(),
                data: STANDARD.encode(&part),
            };
            self.line(&serde_json::to_string(&line).expect("an object line"))?;
            offset += part.len() as u64;
            if next.is_empty() {
                break;
            }
            part = next;
        }
        let found = hex(&hash.finalize());
        if found != sha256 {
            return Err(io::Error::other(format!(
                "the object {sha256} has the content of {found}"
            )));
        }
        self.counts.objects += 1;
        Ok(())
    }

    pub fn audit(&mut self, archived: &ChainedRow) -> io::Result<()> {
        let row = &archived.row;
        let line = AuditLine {
            kind: "audit",
            time_ms: row.ts_ms,
            request_id: &row.request_id,
            source: &row.source,
            action: &row.action,
            subtype: &row.subtype,
            outcome: row.outcome,
            status: row.status,
            principal: &row.principal,
            client_id: row.client_id.as_deref(),
            user: row.user.as_deref(),
            fhir_user: row.fhir_user.as_deref(),
            remote_ip: row.remote_ip.as_deref(),
            resource_type: row.resource_type.as_deref(),
            resource_id: row.resource_id.as_deref(),
            patient: row.patient.as_deref(),
            query: row.query.as_deref(),
            detail: row.detail.as_deref(),
            prev_hash: archived.prev_hash.as_deref().map(hex),
            hash: archived.hash.as_deref().map(hex),
        };
        self.counts.audit_rows += 1;
        self.line(&serde_json::to_string(&line)?)
    }

    /// Writes the trailer, without which it is no archive.
    pub fn finish(mut self) -> io::Result<Counts> {
        let trailer = TrailerLine {
            kind: "trailer".into(),
            documents: self.counts.documents,
            objects: self.counts.objects,
            audit_rows: self.counts.audit_rows,
            sha256: hex(&self.hash.clone().finalize()),
        };
        let trailer = serde_json::to_string(&trailer).expect("a trailer line");
        self.out.write_all(trailer.as_bytes())?;
        self.out.write_all(b"\n")?;
        self.out.finish()?.flush()?;
        Ok(self.counts)
    }
}

/// JSON with no line break in it: between its tokens one is only white space, and inside a string it
/// is written `\n`.
fn on_one_line(json: &str) -> Cow<'_, str> {
    if json.contains(['\n', '\r']) {
        Cow::Owned(json.replace(['\n', '\r'], " "))
    } else {
        Cow::Borrowed(json)
    }
}

/// `meta.lastUpdated` of a stored resource.
fn last_updated(json: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Stamped {
        meta: Meta,
    }
    #[derive(Deserialize)]
    struct Meta {
        #[serde(rename = "lastUpdated")]
        last_updated: String,
    }
    serde_json::from_str::<Stamped>(json)
        .ok()
        .map(|stamped| stamped.meta.last_updated)
}

/// Why an archive is not one to load. The text is for whoever sent it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn refused<T>(why: impl Into<String>) -> Result<T, Refused> {
    Err(Refused(why.into()))
}

/// What comes after the manifest.
#[derive(Debug)]
pub enum Entry {
    Document(ArchivedDocument),
    /// The first part of an object. The rest is read with [`Reader::object`].
    Object(ObjectPart),
    Audit(Box<ChainedRow>),
    /// The trailer: what came before it is whole and as it was written.
    End(Counts),
}

#[derive(Debug)]
pub struct ObjectPart {
    pub sha256: String,
    offset: u64,
    last: bool,
    data: Vec<u8>,
}

/// Reads an archive from `from` part by part. Nothing it gave is known to be as it was written
/// until [`Entry::End`].
pub struct Reader<R: Read> {
    lines: BufReader<flate2::bufread::GzDecoder<BufReader<R>>>,
    hash: Sha256,
    counts: Counts,
    line: Vec<u8>,
    /// The kind of the line before, and what it was of: each comes after the one before it.
    after: Place,
}

/// Where a line belongs: documents by type, id and version, then objects by hash, then the trail.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Place {
    Start,
    Document(String, String, u64),
    Object(String),
    Audit,
}

impl<R: Read> Reader<R> {
    pub fn open(from: R) -> Result<(Manifest, Self), Refused> {
        let mut reader = Self {
            lines: BufReader::with_capacity(
                64 * 1024,
                flate2::bufread::GzDecoder::new(BufReader::with_capacity(64 * 1024, from)),
            ),
            hash: Sha256::new(),
            counts: Counts::default(),
            line: Vec::new(),
            after: Place::Start,
        };
        reader.next_line()?;
        // Before anything else of it is read: another version may have another manifest.
        #[derive(Deserialize)]
        struct Version {
            format: String,
            version: u64,
        }
        let version: Version = match serde_json::from_slice(&reader.line) {
            Ok(version) => version,
            Err(_) => {
                return refused("this is not a tenant archive: its first line names no format")
            }
        };
        if version.format != FORMAT {
            return refused(format!(
                "this is not a tenant archive: its format is `{}`, not `{FORMAT}`",
                version.format
            ));
        }
        if version.version != VERSION {
            return refused(format!(
                "the archive has version {} of the format, and this ReFHIR reads version {VERSION}",
                version.version
            ));
        }
        let manifest: Manifest = serde_json::from_slice(&reader.line)
            .map_err(|err| Refused(format!("the archive's first line cannot be read: {err}")))?;
        reader.hash.update(&reader.line);
        Ok((manifest, reader))
    }

    /// The next line, with the line break it ends in.
    fn next_line(&mut self) -> Result<(), Refused> {
        self.line.clear();
        let read = (&mut self.lines)
            .take(MAX_LINE_BYTES)
            .read_until(b'\n', &mut self.line);
        match read {
            Err(err) => Err(unreadable(&err)),
            Ok(_) if self.line.ends_with(b"\n") => Ok(()),
            Ok(read) if read as u64 == MAX_LINE_BYTES => {
                refused("this is not a tenant archive: it has a line with no end")
            }
            Ok(_) => refused(CUT_SHORT),
        }
    }

    pub fn next(&mut self) -> Result<Entry, Refused> {
        self.next_line()?;
        #[derive(Deserialize)]
        struct Kind<'a> {
            #[serde(borrow)]
            kind: Cow<'a, str>,
        }
        let kind: Kind = parsed(&self.line)?;
        let (entry, place) = match kind.kind.as_ref() {
            "document" => {
                let document = document(&self.line)?;
                let place = Place::Document(
                    document.resource_type.clone(),
                    document.id.clone(),
                    document.version,
                );
                self.counts.documents += 1;
                (Entry::Document(document), place)
            }
            "object" => {
                let part = object_part(&self.line)?;
                if part.offset != 0 {
                    return refused(OUT_OF_ORDER);
                }
                let place = Place::Object(part.sha256.clone());
                self.counts.objects += 1;
                (Entry::Object(part), place)
            }
            "audit" => {
                self.counts.audit_rows += 1;
                (Entry::Audit(Box::new(audit_row(&self.line)?)), Place::Audit)
            }
            "trailer" => return self.end().map(Entry::End),
            other => return refused(format!("the archive has a line of unknown kind `{other}`")),
        };
        if place < self.after || (place == self.after && place != Place::Audit) {
            return refused(OUT_OF_ORDER);
        }
        self.after = place;
        self.hash.update(&self.line);
        Ok(entry)
    }

    /// The content that starts with `first`, to be read to its end and then
    /// [finished](ObjectContent::finish).
    pub fn object(&mut self, first: ObjectPart) -> ObjectContent<'_, R> {
        ObjectContent {
            reader: self,
            hash: Sha256::new(),
            bytes: 0,
            part: first,
            at: 0,
            refused: None,
        }
    }

    /// Checks the trailer, which is the line just read, and that nothing follows it.
    fn end(&mut self) -> Result<Counts, Refused> {
        let trailer: TrailerLine = parsed(&self.line)?;
        if trailer.sha256 != hex(&self.hash.clone().finalize()) {
            return refused(
                "the archive was changed: its SHA-256 is not the one its last line has",
            );
        }
        let counts = Counts {
            documents: trailer.documents,
            objects: trailer.objects,
            audit_rows: trailer.audit_rows,
        };
        if counts != self.counts {
            return refused(format!(
                "the archive is not whole: its last line counts {}, and it has {}",
                json!(counts),
                json!(self.counts)
            ));
        }
        let mut more = [0u8; 1];
        // To the end of the gzip stream, which has a checksum of its own, and of what was sent.
        let rest = self
            .lines
            .read(&mut more)
            .and_then(|read| Ok(read + self.lines.get_mut().get_mut().read(&mut more)?))
            .map_err(|err| unreadable(&err))?;
        if rest > 0 {
            return refused("the archive has something after its last line");
        }
        Ok(self.counts)
    }
}

const CUT_SHORT: &str = "the archive is cut short: it ends before its last line";
const OUT_OF_ORDER: &str = "the archive's lines are not in their order";

fn unreadable(err: &io::Error) -> Refused {
    Refused(match err.kind() {
        io::ErrorKind::UnexpectedEof => CUT_SHORT.to_string(),
        io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => {
            format!("the archive is not gzip, or was changed: {err}")
        }
        _ => format!("the archive could not be read to its end: {err}"),
    })
}

fn parsed<'a, T: Deserialize<'a>>(line: &'a [u8]) -> Result<T, Refused> {
    serde_json::from_slice(line)
        .map_err(|err| Refused(format!("the archive has a line that cannot be read: {err}")))
}

fn document(line: &[u8]) -> Result<ArchivedDocument, Refused> {
    #[derive(Deserialize)]
    struct Line<'a> {
        resource_type: String,
        id: String,
        version_id: String,
        previous_version_id: Option<String>,
        deleted: bool,
        #[serde(borrow)]
        resource: Option<&'a RawValue>,
    }
    let line: Line = parsed(line)?;
    let what = format!("{}/{}", line.resource_type, line.id);
    if line.deleted != line.resource.is_none() {
        return refused(format!(
            "{what} version {}: a deletion has no resource, and every other version has one",
            line.version_id
        ));
    }
    Ok(ArchivedDocument {
        version: version(&line.version_id, &what)?,
        previous: line
            .previous_version_id
            .map(|previous| version(&previous, &what))
            .transpose()?,
        json: line.resource.map(|raw| raw.get().to_string()),
        resource_type: line.resource_type,
        id: line.id,
    })
}

/// A version id, which is a whole number no larger than the database keeps.
pub fn version(text: &str, of: &str) -> Result<u64, Refused> {
    text.parse::<u64>()
        .ok()
        .filter(|version| i64::try_from(*version).is_ok_and(|version| version < i64::MAX))
        .ok_or_else(|| Refused(format!("{of}: `{text}` is not a version id")))
}

fn object_part(line: &[u8]) -> Result<ObjectPart, Refused> {
    #[derive(Deserialize)]
    struct Line<'a> {
        sha256: String,
        offset: u64,
        last: bool,
        #[serde(borrow)]
        data: Cow<'a, str>,
    }
    let line: Line = parsed(line)?;
    // It becomes the name of an object in the store.
    if line.sha256.len() != 64 || !line.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return refused(format!("`{}` is not a SHA-256", line.sha256));
    }
    Ok(ObjectPart {
        data: STANDARD
            .decode(line.data.as_bytes())
            .map_err(|err| Refused(format!("the object {}: {err}", line.sha256)))?,
        sha256: line.sha256,
        offset: line.offset,
        last: line.last,
    })
}

fn audit_row(line: &[u8]) -> Result<ChainedRow, Refused> {
    #[derive(Deserialize)]
    struct Line {
        time_ms: u64,
        request_id: String,
        source: String,
        action: String,
        subtype: String,
        outcome: u8,
        status: u16,
        principal: String,
        client_id: Option<String>,
        user: Option<String>,
        fhir_user: Option<String>,
        remote_ip: Option<String>,
        resource_type: Option<String>,
        resource_id: Option<String>,
        patient: Option<String>,
        query: Option<String>,
        detail: Option<String>,
        prev_hash: Option<String>,
        hash: Option<String>,
    }
    let line: Line = parsed(line)?;
    let bytes = |text: Option<String>| text.as_deref().map(unhex).transpose();
    Ok(ChainedRow {
        prev_hash: bytes(line.prev_hash)?,
        hash: bytes(line.hash)?,
        row: AuditRow {
            id: 0,
            ts_ms: line.time_ms,
            request_id: line.request_id,
            source: line.source,
            action: line.action,
            subtype: line.subtype,
            outcome: line.outcome,
            status: line.status,
            principal: line.principal,
            client_id: line.client_id,
            user: line.user,
            fhir_user: line.fhir_user,
            remote_ip: line.remote_ip,
            resource_type: line.resource_type,
            resource_id: line.resource_id,
            patient: line.patient,
            query: line.query,
            detail: line.detail,
        },
    })
}

/// The content of one object, as the lines that carry it are read.
pub struct ObjectContent<'a, R: Read> {
    reader: &'a mut Reader<R>,
    hash: Sha256,
    bytes: u64,
    part: ObjectPart,
    at: usize,
    refused: Option<Refused>,
}

impl<R: Read> ObjectContent<'_, R> {
    /// The size of the content, once all of it was read and has the hash it is named by.
    pub fn finish(mut self) -> Result<u64, Refused> {
        // Whoever took it may have stopped where it ends, without asking for more.
        let read = io::copy(&mut self, &mut io::sink());
        if let Some(refused) = self.refused {
            return Err(refused);
        }
        read.map_err(|err| unreadable(&err))?;
        if hex(&self.hash.finalize()) != self.part.sha256 {
            return refused(format!(
                "the archive was changed: the object {} has other content",
                self.part.sha256
            ));
        }
        Ok(self.bytes)
    }

    fn next_part(&mut self) -> Result<(), Refused> {
        self.reader.next_line()?;
        let part = object_part(&self.reader.line)?;
        if part.sha256 != self.part.sha256 || part.offset != self.bytes || part.data.is_empty() {
            return refused(OUT_OF_ORDER);
        }
        self.reader.hash.update(&self.reader.line);
        self.part = part;
        self.at = 0;
        Ok(())
    }
}

impl<R: Read> Read for ObjectContent<'_, R> {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        if self.refused.is_some() {
            return Err(io::Error::other("the archive cannot be read"));
        }
        if self.at == self.part.data.len() {
            if self.part.last {
                return Ok(0);
            }
            if let Err(refused) = self.next_part() {
                self.refused = Some(refused);
                return Err(io::Error::other("the archive cannot be read"));
            }
        }
        let take = into.len().min(self.part.data.len() - self.at);
        let taken = &self.part.data[self.at..self.at + take];
        into[..take].copy_from_slice(taken);
        self.hash.update(taken);
        self.bytes += take as u64;
        self.at += take;
        Ok(take)
    }
}

pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut text, byte| {
            let _ = write!(text, "{byte:02x}");
            text
        })
}

fn unhex(text: &str) -> Result<Vec<u8>, Refused> {
    let digits = text.as_bytes();
    let pairs = digits.chunks(2).map(|pair| {
        let pair = std::str::from_utf8(pair)
            .ok()
            .filter(|pair| pair.len() == 2)?;
        u8::from_str_radix(pair, 16).ok()
    });
    pairs
        .collect::<Option<Vec<u8>>>()
        .ok_or_else(|| Refused(format!("`{text}` is not a hash in hex")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> Manifest {
        Manifest {
            kind: "manifest".into(),
            format: FORMAT.into(),
            version: VERSION,
            tenant: "acme".into(),
            refhir_version: "1.2.3".into(),
            taken_at: "2027-01-01T00:00:00.000Z".into(),
            fhir_version: "4.0.1".into(),
            last_version_id: "9".into(),
            settings: json!({"packages": []}),
            packages: vec!["hl7.fhir.r4.core@4.0.1".into()],
        }
    }

    fn document(id: &str, version: u64, json: Option<&str>) -> ArchivedDocument {
        ArchivedDocument {
            resource_type: "Patient".into(),
            id: id.into(),
            version,
            previous: (version > 1).then(|| version - 1),
            json: json.map(str::to_string),
        }
    }

    fn sample() -> (Vec<ArchivedDocument>, Vec<u8>, ChainedRow) {
        // A decimal and a key order that reading and writing it again would not keep.
        let odd = r#"{"resourceType":"Patient","z":38.60,"a":1e2,"meta":{"lastUpdated":"2026-05-04T03:02:01.000Z"}}"#;
        let documents = vec![
            document("a", 1, Some(odd)),
            document("a", 2, None),
            document("b", 1, Some("{\"resourceType\":\n\"Patient\"}")),
        ];
        let file: Vec<u8> = (0..PART_BYTES * 2 + 17)
            .map(|at| (at % 251) as u8)
            .collect();
        let audit = ChainedRow {
            row: AuditRow {
                ts_ms: 7,
                request_id: "r".into(),
                outcome: 4,
                status: 404,
                query: Some("name=\"x\"\n".into()),
                ..AuditRow::default()
            },
            prev_hash: Some(vec![0; 32]),
            hash: Some(vec![0xab; 32]),
        };
        (documents, file, audit)
    }

    fn written() -> Vec<u8> {
        let (documents, file, audit) = sample();
        let mut out = Vec::new();
        let mut writer = Writer::new(&mut out, &manifest()).unwrap();
        for document in &documents {
            writer.document(document).unwrap();
        }
        let sha256 = hex(&Sha256::digest(&file));
        writer.object(&sha256, &mut &file[..]).unwrap();
        writer.audit(&audit).unwrap();
        writer.audit(&audit).unwrap();
        writer.finish().unwrap();
        out
    }

    type Everything = (Vec<ArchivedDocument>, Vec<Vec<u8>>, Vec<ChainedRow>);

    fn read(bytes: &[u8]) -> Result<Everything, Refused> {
        let (found, mut reader) = Reader::open(bytes)?;
        assert_eq!(found, manifest());
        let mut all = Everything::default();
        loop {
            match reader.next()? {
                Entry::Document(document) => all.0.push(document),
                Entry::Object(first) => {
                    let mut content = reader.object(first);
                    let mut file = Vec::new();
                    let _ = content.read_to_end(&mut file);
                    assert_eq!(content.finish()?, file.len() as u64);
                    all.1.push(file);
                }
                Entry::Audit(row) => all.2.push(*row),
                Entry::End(_) => return Ok(all),
            }
        }
    }

    fn plain(bytes: &[u8]) -> String {
        let mut text = String::new();
        flate2::read::GzDecoder::new(bytes)
            .read_to_string(&mut text)
            .unwrap();
        text
    }

    fn packed(text: &str) -> Vec<u8> {
        let mut out = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        out.write_all(text.as_bytes()).unwrap();
        out.finish().unwrap()
    }

    #[test]
    fn what_is_written_is_what_is_read() {
        let (mut documents, file, audit) = sample();
        let (read_documents, files, rows) = read(&written()).unwrap();
        // White space between tokens is all that may differ.
        documents[2].json = Some("{\"resourceType\": \"Patient\"}".into());
        assert_eq!(read_documents, documents);
        assert_eq!(files, [file]);
        assert_eq!(rows, [audit.clone(), audit]);

        let text = plain(&written());
        let second: Value = serde_json::from_str(text.lines().nth(1).unwrap()).unwrap();
        assert_eq!(second["last_updated"], "2026-05-04T03:02:01.000Z");
        assert!(text.contains(r#""z":38.60,"a":1e2"#), "the stored text");
        let deletion: Value = serde_json::from_str(text.lines().nth(2).unwrap()).unwrap();
        assert_eq!(deletion["deleted"], true);
        assert_eq!(deletion["last_updated"], Value::Null);
    }

    #[test]
    fn one_that_is_cut_short_or_changed_is_refused() {
        let whole = written();
        for cut in [0, 1, 20, whole.len() / 2, whole.len() - 9, whole.len() - 1] {
            let refused = read(&whole[..cut]).unwrap_err();
            assert!(refused.0.contains("cut short"), "{cut}: {refused}");
        }
        for at in (0..whole.len()).step_by(whole.len() / 40) {
            let mut changed = whole.clone();
            changed[at] ^= 0x10;
            // A few bytes of a gzip header (its time, its system) say nothing of the content.
            if (4..10).contains(&at) {
                continue;
            }
            assert!(read(&changed).is_err(), "byte {at} changed unseen");
        }
        let mut longer = whole.clone();
        longer.push(b'x');
        assert!(read(&longer).unwrap_err().0.contains("after its last line"));

        // Changed and packed again, so gzip has nothing to say.
        let text = plain(&whole);
        for (from, to, why) in [
            ("38.60", "38.61", "SHA-256"),
            ("\"status\":404", "\"status\":200", "SHA-256"),
            ("\"documents\":3", "\"documents\":2", "counts"),
            ("\"version\":1", "\"version\":2", "version 2 of the format"),
            (FORMAT, "another-format", "not a tenant archive"),
            (
                "\"deleted\":true",
                "\"deleted\":false",
                "a deletion has no resource",
            ),
            (
                "\"version_id\":\"2\"",
                "\"version_id\":\"x\"",
                "not a version id",
            ),
        ] {
            assert!(text.contains(from), "{from}");
            let refused = read(&packed(&text.replacen(from, to, 1))).unwrap_err();
            assert!(refused.0.contains(why), "{from} -> {to}: {refused}");
        }
        // A line taken out, or moved.
        let lines: Vec<&str> = text.lines().collect();
        let mut fewer = lines.clone();
        fewer.remove(1);
        assert!(read(&packed(&(fewer.join("\n") + "\n"))).is_err());
        let mut moved = lines.clone();
        moved.swap(1, 2);
        let refused = read(&packed(&(moved.join("\n") + "\n"))).unwrap_err();
        assert!(refused.0.contains("order"), "{refused}");
        let unfinished = lines[..lines.len() - 1].join("\n") + "\n";
        let refused = read(&packed(&unfinished)).unwrap_err();
        assert!(refused.0.contains("cut short"), "{refused}");

        for other in ["", "not json\n", "{}\n", "[1]\n"] {
            assert!(read(&packed(other)).is_err(), "{other}");
        }
        assert!(read(b"plain text").is_err());
    }

    #[test]
    fn an_object_that_is_not_what_it_is_named_is_not_written() {
        let mut out = Vec::new();
        let mut writer = Writer::new(&mut out, &manifest()).unwrap();
        let named = hex(&Sha256::digest(b"one"));
        assert!(writer.object(&named, &mut &b"two"[..]).is_err());
    }
}
