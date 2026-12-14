//! The user's translation model: a GGUF v3 file that stays where the user keeps it.
//!
//! The header is untrusted input. It is read with hard limits (32 MiB of
//! metadata, string lengths, array sizes, nesting depth, tensor counts) and only
//! the few keys the app needs are kept. Loading the weights is llama-server's job;
//! the Save transaction proves it with a test translation.
//! Layout: <https://github.com/ggml-org/ggml/blob/master/docs/gguf.md>.

use crate::text::{Text, arg, say};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read};
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use crate::jstext;

const METADATA_LIMIT: u64 = 32 * 1024 * 1024;
const MAX_STRING: u64 = 8 * 1024 * 1024;
const MAX_KEY: u64 = 65_535;
/// `GGML_MAX_NAME`.
const MAX_TENSOR_NAME: u64 = 64;
const MAX_ARRAY: u64 = 2_000_000;
const MAX_DEPTH: u32 = 3;
const MAX_TENSORS: u64 = 200_000;
const MAX_KEYS: u64 = 100_000;
const MAX_TEMPLATE: usize = 128 * 1024;
const MIN_FILE: u64 = 64;
const MAX_FILE: u64 = 1 << 45;
pub const MIN_CONTEXT: u32 = 2048;
const HASH_CHUNK: usize = 4 * 1024 * 1024;
#[cfg(windows)]
const FILE_SHARE_READ: u32 = 1;

#[derive(Debug, Error)]
pub enum GgufError {
    #[error("{}", say(&Text::CouldNotReadModelFile { e0: arg(&.0) }))]
    Io(#[from] io::Error),
    #[error("{}", say(&Text::ChooseGgufFileAppDoesNot))]
    NotGgufFile,
    #[error("{}", say(&Text::FileNotGgufVChooseNewer))]
    Version,
    #[error("{}", say(&Text::GgufFileCutShortMetadataOver))]
    Truncated,
    #[error("{}", say(&Text::InvalidGgufFile { e0: arg(&.0) }))]
    Invalid(Text),
    #[error("{}", say(&Text::ModelSplitIntoSeveralGgufFiles))]
    Split,
    #[error("{}", say(&Text::ModelNeedsChatTemplateInsideGguf))]
    Template,
    #[error("{}", say(&Text::ModelHasNoContextLengthContext))]
    Context,
    #[error("{}", say(&Text::ModelFileChangedDuringCheckWait))]
    Changed,
    #[error("{}", say(&Text::ModelCheckCancelled))]
    Cancelled,
}

/// What the app needs from a GGUF header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    pub architecture: String,
    /// `general.name`, or the file name; at most 120 characters.
    pub name: String,
    pub context_length: u32,
    pub template_sha256: String,
    pub tensors: u64,
    /// `general.file_type` as llama.cpp names it (`Q4_K_M`), when it is a known type.
    pub quantization: Option<&'static str>,
    /// File size in bytes.
    pub bytes: u64,
}

/// llama.cpp's `llama_ftype` values that a GGUF may store in `general.file_type`.
const fn quantization(file_type: u64) -> Option<&'static str> {
    Some(match file_type {
        0 => "F32",
        1 => "F16",
        2 => "Q4_0",
        3 => "Q4_1",
        7 => "Q8_0",
        8 => "Q5_0",
        9 => "Q5_1",
        10 => "Q2_K",
        11 => "Q3_K_S",
        12 => "Q3_K_M",
        13 => "Q3_K_L",
        14 => "Q4_K_S",
        15 => "Q4_K_M",
        16 => "Q5_K_S",
        17 => "Q5_K_M",
        18 => "Q6_K",
        19 => "IQ2_XXS",
        20 => "IQ2_XS",
        21 => "Q2_K_S",
        22 => "IQ3_XS",
        23 => "IQ3_XXS",
        24 => "IQ1_S",
        25 => "IQ4_NL",
        26 => "IQ3_S",
        27 => "IQ3_M",
        28 => "IQ2_S",
        29 => "IQ2_M",
        30 => "IQ4_XS",
        31 => "IQ1_M",
        32 => "BF16",
        36 => "TQ1_0",
        37 => "TQ2_0",
        _ => return None,
    })
}

/// Size and times of a file: a cheap check that a hashed file is still the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Stamp {
    pub bytes: u64,
    pub modified_ns: Option<u64>,
    /// Copies on Windows keep the modification time; the creation time changes.
    pub created_ns: Option<u64>,
}

fn nanos(time: io::Result<SystemTime>) -> Option<u64> {
    let since = time.ok()?.duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(since.as_nanos()).ok()
}

impl Stamp {
    /// Extracts a [`Stamp`] from already-queried file metadata (such as an open handle).
    ///
    /// # Errors
    /// `NotGgufFile` when the metadata is not for a regular file.
    pub fn from_metadata(metadata: &fs::Metadata) -> Result<Self, GgufError> {
        if !metadata.is_file() {
            return Err(GgufError::NotGgufFile);
        }
        Ok(Self { bytes: metadata.len(), modified_ns: nanos(metadata.modified()), created_ns: nanos(metadata.created()) })
    }

    /// # Errors
    /// I/O errors, or `NotGgufFile` when the path is not a regular file.
    pub fn of(path: &Path) -> Result<Self, GgufError> {
        Self::from_metadata(&fs::metadata(path)?)
    }
}

/// An open read-only handle pinning a verified GGUF in place while it loads.
///
/// On Windows the handle opens with `FILE_SHARE_READ` only so concurrent
/// writers, deleters, and renames over the path fail while `llama-server`
/// opens and maps the file.
#[derive(Debug)]
pub struct GgufPin {
    file: File,
    path: PathBuf,
    stamp: Stamp,
}

/// Opens a verified GGUF read-only (with `FILE_SHARE_READ` on Windows) and
/// proves both the opened handle and the path still match its saved [`Stamp`].
///
/// # Errors
/// [`GgufError::Changed`] if the file no longer matches its saved stamp,
/// [`GgufError::NotGgufFile`] if it is not a regular file, or [`GgufError::Io`]
/// if it is missing, locked by a writer, or unreadable.
pub fn pin_unchanged(gguf: &Gguf) -> Result<GgufPin, GgufError> {
    if Stamp::of(&gguf.path)? != gguf.stamp {
        return Err(GgufError::Changed);
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    options.share_mode(FILE_SHARE_READ);
    let file = options.open(&gguf.path)?;
    if Stamp::from_metadata(&file.metadata()?)? != gguf.stamp || Stamp::of(&gguf.path)? != gguf.stamp {
        return Err(GgufError::Changed);
    }
    Ok(GgufPin { file, path: gguf.path.clone(), stamp: gguf.stamp })
}

impl GgufPin {
    /// Re-verifies that both the pinned handle and its path still match the saved [`Stamp`].
    ///
    /// # Errors
    /// [`GgufError::Changed`] if the file changed, [`GgufError::NotGgufFile`]
    /// if the path is no longer a regular file, or [`GgufError::Io`] on I/O error.
    pub fn verify_still_unchanged(&self) -> Result<(), GgufError> {
        if Stamp::from_metadata(&self.file.metadata()?)? != self.stamp || Stamp::of(&self.path)? != self.stamp {
            return Err(GgufError::Changed);
        }
        Ok(())
    }
}

/// A verified GGUF, as stored in `settings.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Gguf {
    pub path: PathBuf,
    pub sha256: String,
    pub stamp: Stamp,
    pub context_length: u32,
}

impl Gguf {
    /// Shape checks for a value read back from disk.
    ///
    /// # Errors
    /// A message naming the bad field.
    pub fn check(&self) -> Result<(), Text> {
        if !self.path.is_absolute() || !has_gguf_extension(&self.path) {
            return Err(Text::InvalidGgufPath);
        }
        if self.sha256.len() != 64 || !self.sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
            return Err(Text::InvalidGgufSha);
        }
        if self.context_length < MIN_CONTEXT {
            return Err(Text::ModelContextUnderTokens);
        }
        Ok(())
    }

    /// The file still has the size and times it had when it was hashed.
    ///
    /// # Errors
    /// The file is missing or unreadable.
    pub fn unchanged(&self) -> Result<bool, GgufError> {
        Ok(Stamp::of(&self.path)? == self.stamp)
    }

    /// [`Self::unchanged`] read as a verdict: a different stamp, a missing
    /// file or something that is no longer a file means the GGUF changed;
    /// any other I/O failure (access denied, a share that is briefly away)
    /// says nothing about the file and must not be taken as a change.
    #[must_use]
    pub fn freshness(&self) -> Freshness {
        match self.unchanged() {
            Ok(true) => Freshness::Unchanged,
            Ok(false) => Freshness::Changed,
            Err(error) if means_changed(&error) => Freshness::Changed,
            Err(error) => Freshness::Unavailable(error),
        }
    }
}

/// What a stamp check found; see [`Gguf::freshness`].
#[derive(Debug)]
pub enum Freshness {
    Unchanged,
    Changed,
    Unavailable(GgufError),
}

/// Whether a stamp or pin error proves the GGUF changed (rather than that it
/// could not be read right now).
#[must_use]
pub fn means_changed(error: &GgufError) -> bool {
    matches!(error, GgufError::Changed | GgufError::NotGgufFile) || matches!(error, GgufError::Io(io) if io.kind() == io::ErrorKind::NotFound)
}

fn has_gguf_extension(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("gguf"))
}

/// Header checks, then a full sha256, then proof that the file did not change meanwhile.
///
/// # Errors
/// Any [`GgufError`]; `Cancelled` as soon as `cancel` fires.
pub fn fingerprint(path: &Path, cancel: &CancellationToken) -> Result<(Gguf, Header), GgufError> {
    if !path.is_absolute() || !has_gguf_extension(path) {
        return Err(GgufError::NotGgufFile);
    }
    let before = Stamp::of(path)?;
    let (header, read) = inspect(path)?;
    if read != before {
        return Err(GgufError::Changed);
    }
    let sha256 = sha256_file(path, cancel)?;
    if Stamp::of(path)? != before {
        return Err(GgufError::Changed);
    }
    Ok((Gguf { path: path.to_path_buf(), sha256, stamp: before, context_length: header.context_length }, header))
}

/// sha256 of a file, read in 4 MiB chunks so a cancel takes effect quickly.
///
/// # Errors
/// I/O errors or `Cancelled`.
pub fn sha256_file(path: &Path, cancel: &CancellationToken) -> Result<String, GgufError> {
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0_u8; HASH_CHUNK];
    loop {
        if cancel.is_cancelled() {
            return Err(GgufError::Cancelled);
        }
        let read = file.read(&mut buffer)?;
        let Some(chunk) = buffer.get(..read) else { return Err(GgufError::Truncated) };
        if chunk.is_empty() {
            break;
        }
        hash.update(chunk);
    }
    Ok(hex::encode(hash.finalize()))
}

/// Reads the GGUF header within [`METADATA_LIMIT`] bytes, with the [`Stamp`]
/// of the bytes it read: the stamp is taken from the open handle, and the
/// handle must still have it after parsing (a file changed in place while it
/// was read is [`GgufError::Changed`]).
///
/// # Errors
/// [`GgufError`] describing the first problem found.
pub fn inspect(path: &Path) -> Result<(Header, Stamp), GgufError> {
    let file = match File::open(path) {
        Ok(file) => file,
        // Windows refuses to open a folder: say what it is.
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied && fs::metadata(path).is_ok_and(|metadata| !metadata.is_file()) => {
            return Err(GgufError::NotGgufFile);
        }
        Err(error) => return Err(error.into()),
    };
    let stamp = Stamp::from_metadata(&file.metadata()?)?;
    let header = read_from(&file, stamp, path)?;
    if Stamp::from_metadata(&file.metadata()?)? != stamp {
        return Err(GgufError::Changed);
    }
    Ok((header, stamp))
}

/// Reads the header of the saved GGUF through a handle proven to match its
/// saved [`Stamp`] (path and handle, before and after parsing): the header
/// describes exactly the bytes that were saved, or the read fails.
///
/// # Errors
/// [`GgufError::Changed`] when the file no longer matches its saved stamp;
/// any other [`GgufError`] from opening or parsing it.
pub fn inspect_saved(gguf: &Gguf) -> Result<Header, GgufError> {
    let pin = pin_unchanged(gguf)?;
    let header = read_from(&pin.file, pin.stamp, &pin.path)?;
    pin.verify_still_unchanged()?;
    Ok(header)
}

/// Parses the header from an open handle whose metadata gave `stamp`.
fn read_from(file: &File, stamp: Stamp, path: &Path) -> Result<Header, GgufError> {
    let size = stamp.bytes;
    if !(MIN_FILE..=MAX_FILE).contains(&size) {
        return Err(GgufError::Invalid(Text::EmptyOversizedFile));
    }
    let mut reader = Bounded { inner: BufReader::new(file), left: METADATA_LIMIT.min(size) };
    let parsed = read_header(&mut reader, size)?;
    let name = parsed.name.unwrap_or_else(|| path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
    Ok(Header {
        architecture: parsed.architecture,
        name: name.chars().take(120).collect(),
        context_length: parsed.context_length,
        template_sha256: parsed.template_sha256,
        tensors: parsed.tensors,
        quantization: parsed.file_type.and_then(quantization),
        bytes: size,
    })
}

/// A reader that refuses to go past a byte budget.
struct Bounded<R> {
    inner: R,
    left: u64,
}

impl<R: Read> Bounded<R> {
    fn spend(&mut self, count: u64) -> Result<(), GgufError> {
        self.left = self.left.checked_sub(count).ok_or(GgufError::Truncated)?;
        Ok(())
    }

    fn bytes<const N: usize>(&mut self) -> Result<[u8; N], GgufError> {
        self.spend(u64::try_from(N).map_err(|_| GgufError::Truncated)?)?;
        let mut buffer = [0; N];
        self.inner.read_exact(&mut buffer).map_err(eof_is_truncation)?;
        Ok(buffer)
    }

    fn u32(&mut self) -> Result<u32, GgufError> {
        Ok(u32::from_le_bytes(self.bytes()?))
    }

    fn u64(&mut self) -> Result<u64, GgufError> {
        Ok(u64::from_le_bytes(self.bytes()?))
    }

    fn skip(&mut self, count: u64) -> Result<(), GgufError> {
        self.spend(count)?;
        let copied = io::copy(&mut (&mut self.inner).take(count), &mut io::sink())?;
        if copied == count { Ok(()) } else { Err(GgufError::Truncated) }
    }

    /// A length-prefixed string: decoded (strict UTF-8) when `keep`, skipped otherwise.
    fn string(&mut self, keep: bool, max: u64) -> Result<Option<String>, GgufError> {
        let length = self.u64()?;
        if length > max {
            return Err(GgufError::Invalid(Text::MetadataStringTooLong));
        }
        if !keep {
            self.skip(length)?;
            return Ok(None);
        }
        self.spend(length)?;
        let mut raw = vec![0; usize::try_from(length).map_err(|_| GgufError::Truncated)?];
        self.inner.read_exact(&mut raw).map_err(eof_is_truncation)?;
        String::from_utf8(raw).map(Some).map_err(|_| GgufError::Invalid(Text::MetadataStringNotUtf))
    }
}

fn eof_is_truncation(error: io::Error) -> GgufError {
    if error.kind() == io::ErrorKind::UnexpectedEof { GgufError::Truncated } else { GgufError::Io(error) }
}

enum Value {
    Text(String),
    Unsigned(u64),
    Other,
}

/// Width in bytes of the fixed-size GGUF value types.
const fn width(kind: u32) -> Option<u64> {
    match kind {
        0 | 1 | 7 => Some(1),
        2 | 3 => Some(2),
        4..=6 => Some(4),
        10..=12 => Some(8),
        _ => None,
    }
}

const STRING: u32 = 8;
const ARRAY: u32 = 9;

fn value<R: Read>(reader: &mut Bounded<R>, kind: u32, keep: bool, depth: u32) -> Result<Value, GgufError> {
    match kind {
        STRING => Ok(reader.string(keep, MAX_STRING)?.map_or(Value::Other, Value::Text)),
        ARRAY => {
            if depth > MAX_DEPTH {
                return Err(GgufError::Invalid(Text::MetadataArraysNestedTooDeep));
            }
            let element = reader.u32()?;
            let count = reader.u64()?;
            if count > MAX_ARRAY {
                return Err(GgufError::Invalid(Text::MetadataArrayTooLarge));
            }
            if let Some(width) = width(element) {
                reader.skip(count.checked_mul(width).ok_or(GgufError::Truncated)?)?;
            } else {
                for _ in 0..count {
                    value(reader, element, false, depth + 1)?;
                }
            }
            Ok(Value::Other)
        }
        // Integers and bool: the kept keys are lengths, counts and flags.
        0 | 7 => Ok(keep_unsigned(keep, u64::from(u8::from_le_bytes(reader.bytes()?)))),
        2 => Ok(keep_unsigned(keep, u64::from(u16::from_le_bytes(reader.bytes()?)))),
        4 => Ok(keep_unsigned(keep, u64::from(reader.u32()?))),
        10 => Ok(keep_unsigned(keep, reader.u64()?)),
        // Some converters store lengths as signed integers; negative ones are not lengths.
        5 => Ok(u64::try_from(i32::from_le_bytes(reader.bytes()?)).map_or(Value::Other, |n| keep_unsigned(keep, n))),
        11 => Ok(u64::try_from(i64::from_le_bytes(reader.bytes()?)).map_or(Value::Other, |n| keep_unsigned(keep, n))),
        _ => {
            let width = width(kind).ok_or(GgufError::Invalid(Text::UnsupportedMetadataType))?;
            reader.skip(width)?;
            Ok(Value::Other)
        }
    }
}

const fn keep_unsigned(keep: bool, number: u64) -> Value {
    if keep { Value::Unsigned(number) } else { Value::Other }
}

struct Parsed {
    architecture: String,
    name: Option<String>,
    context_length: u32,
    template_sha256: String,
    tensors: u64,
    file_type: Option<u64>,
}

#[derive(Default)]
struct Kept {
    architecture: Option<Value>,
    name: Option<Value>,
    file_type: Option<Value>,
    alignment: Option<Value>,
    template: Option<Value>,
    split_count: Option<Value>,
    /// `<key>.context_length` values: the architecture is not known yet when they are read.
    contexts: Vec<(String, Value)>,
}

/// llama.cpp architecture names: 1 to 64 of `[a-z0-9_-]`, not starting or
/// ending with `-` (`llama`, `qwen3_moe`, `command-r`, `gpt-oss`). The name only
/// builds the metadata key `<arch>.context_length` and is shown; it never
/// reaches a path or a command line.
fn valid_architecture(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

fn read_header<R: Read>(reader: &mut Bounded<R>, size: u64) -> Result<Parsed, GgufError> {
    if reader.bytes::<4>()? != *b"GGUF" || reader.u32()? != 3 {
        return Err(GgufError::Version);
    }
    let tensors = reader.u64()?;
    let count = reader.u64()?;
    if tensors == 0 || tensors > MAX_TENSORS || count > MAX_KEYS {
        return Err(GgufError::Invalid(Text::InvalidTensorMetadataKeyCount));
    }

    let mut kept = Kept::default();
    let mut keys = HashSet::new();
    for _ in 0..count {
        let key = reader.string(true, MAX_KEY)?.unwrap_or_default();
        let slot = match key.as_str() {
            "general.architecture" => Some(&mut kept.architecture),
            "general.name" => Some(&mut kept.name),
            "general.file_type" => Some(&mut kept.file_type),
            "general.alignment" => Some(&mut kept.alignment),
            "tokenizer.chat_template" => Some(&mut kept.template),
            "split.count" => Some(&mut kept.split_count),
            _ => None,
        };
        let is_context = key.ends_with(".context_length");
        let kind = reader.u32()?;
        let parsed = value(reader, kind, slot.is_some() || is_context, 0)?;
        if let Some(slot) = slot {
            *slot = Some(parsed);
        } else if is_context {
            kept.contexts.push((key.clone(), parsed));
        }
        if !keys.insert(key) {
            return Err(GgufError::Invalid(Text::DuplicateMetadataKey));
        }
    }

    let alignment = match kept.alignment {
        None => 32,
        Some(Value::Unsigned(n)) if (1..=4096).contains(&n) && n.is_power_of_two() => n,
        Some(_) => return Err(GgufError::Invalid(Text::InvalidAlignment)),
    };
    let mut last_offset = 0;
    for _ in 0..tensors {
        reader.string(false, MAX_TENSOR_NAME)?;
        let dimensions = reader.u32()?;
        if !(1..=4).contains(&dimensions) {
            return Err(GgufError::Invalid(Text::InvalidTensorDimensions));
        }
        for _ in 0..dimensions {
            if reader.u64()? == 0 {
                return Err(GgufError::Invalid(Text::EmptyTensor));
            }
        }
        reader.u32()?;
        let offset = reader.u64()?;
        if offset % alignment != 0 {
            return Err(GgufError::Invalid(Text::TensorOffsetNotAligned));
        }
        last_offset = last_offset.max(offset);
    }
    let header_end = METADATA_LIMIT.min(size) - reader.left;
    let data_start = header_end.div_ceil(alignment).checked_mul(alignment).ok_or(GgufError::Truncated)?;
    if data_start.checked_add(last_offset).is_none_or(|start| start >= size) {
        return Err(GgufError::Invalid(Text::TensorDataMissing));
    }

    let Some(Value::Text(architecture)) = kept.architecture else { return Err(GgufError::Invalid(Text::ModelArchitectureMissing)) };
    if !valid_architecture(&architecture) {
        return Err(GgufError::Invalid(Text::InvalidModelArchitectureName));
    }
    if matches!(kept.split_count, Some(Value::Unsigned(n)) if n > 1) {
        return Err(GgufError::Split);
    }
    let Some(Value::Text(template)) = kept.template else { return Err(GgufError::Template) };
    if jstext::trim(&template).is_empty() || template.len() > MAX_TEMPLATE {
        return Err(GgufError::Template);
    }
    let context_key = format!("{architecture}.context_length");
    let context = kept.contexts.into_iter().find(|(key, _)| *key == context_key).map(|(_, value)| value);
    let Some(Value::Unsigned(context)) = context else { return Err(GgufError::Context) };
    let context_length = u32::try_from(context).unwrap_or(u32::MAX);
    if context_length < MIN_CONTEXT {
        return Err(GgufError::Context);
    }
    Ok(Parsed {
        architecture,
        name: match kept.name {
            Some(Value::Text(name)) => Some(name),
            _ => None,
        },
        context_length,
        template_sha256: hex::encode(Sha256::digest(template.as_bytes())),
        tensors,
        file_type: match kept.file_type {
            Some(Value::Unsigned(file_type)) => Some(file_type),
            _ => None,
        },
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Builds a small but well-formed GGUF v3 file.
    pub(crate) struct Builder {
        keys: Vec<(String, Vec<u8>)>,
        tensors: u64,
        tail: usize,
    }

    fn text(value: &str) -> Vec<u8> {
        let mut out = u64::try_from(value.len()).unwrap().to_le_bytes().to_vec();
        out.extend_from_slice(value.as_bytes());
        out
    }

    impl Builder {
        pub(crate) fn llama(context: u32) -> Self {
            Self { keys: Vec::new(), tensors: 1, tail: 64 }
                .string("general.architecture", "llama")
                .string("general.name", "Tiny test model")
                .string("tokenizer.chat_template", "{{ messages }}")
                .typed("llama.context_length", 4, &context.to_le_bytes())
        }

        pub(crate) fn string(self, key: &str, value: &str) -> Self {
            self.typed(key, STRING, &text(value))
        }

        pub(crate) fn typed(mut self, key: &str, kind: u32, payload: &[u8]) -> Self {
            let mut entry = kind.to_le_bytes().to_vec();
            entry.extend_from_slice(payload);
            self.keys.retain(|(name, _)| name != key);
            self.keys.push((key.to_owned(), entry));
            self
        }

        pub(crate) fn without(mut self, key: &str) -> Self {
            self.keys.retain(|(name, _)| name != key);
            self
        }

        pub(crate) fn bytes(&self) -> Vec<u8> {
            let mut out = b"GGUF".to_vec();
            out.extend_from_slice(&3_u32.to_le_bytes());
            out.extend_from_slice(&self.tensors.to_le_bytes());
            out.extend_from_slice(&u64::try_from(self.keys.len()).unwrap().to_le_bytes());
            for (key, entry) in &self.keys {
                out.extend(text(key));
                out.extend_from_slice(entry);
            }
            for index in 0..self.tensors {
                out.extend(text(&format!("t{index}")));
                out.extend_from_slice(&1_u32.to_le_bytes());
                out.extend_from_slice(&8_u64.to_le_bytes());
                out.extend_from_slice(&0_u32.to_le_bytes());
                out.extend_from_slice(&(index * 32).to_le_bytes());
            }
            out.resize(out.len().div_ceil(32) * 32 + self.tail + usize::try_from(self.tensors).unwrap() * 32, 0);
            out
        }

        pub(crate) fn write(&self, folder: &Path, name: &str) -> PathBuf {
            let path = folder.join(name);
            fs::write(&path, self.bytes()).unwrap();
            path
        }
    }

    #[test]
    fn reads_the_kept_keys() {
        let folder = tempfile::tempdir().unwrap();
        let (header, _) = inspect(&Builder::llama(32768).write(folder.path(), "m.gguf")).unwrap();
        assert_eq!(header.architecture, "llama");
        assert_eq!(header.name, "Tiny test model");
        assert_eq!(header.context_length, 32768);
        assert_eq!(header.template_sha256, hex::encode(Sha256::digest(b"{{ messages }}")));
        assert_eq!(header.quantization, None, "no general.file_type");
        assert_eq!(header.bytes, fs::metadata(folder.path().join("m.gguf")).unwrap().len());

        let typed = Builder::llama(32768).typed("general.file_type", 4, &15_u32.to_le_bytes()).write(folder.path(), "q.gguf");
        assert_eq!(inspect(&typed).unwrap().0.quantization, Some("Q4_K_M"));
        let unknown = Builder::llama(32768).typed("general.file_type", 4, &999_u32.to_le_bytes()).write(folder.path(), "u.gguf");
        assert_eq!(inspect(&unknown).unwrap().0.quantization, None, "an unknown type is left out, not guessed");
    }

    #[test]
    fn rejects_unusable_models_with_a_reason() {
        let folder = tempfile::tempdir().unwrap();
        let cases = [
            (Builder::llama(1024), "context dưới 2048"),
            (Builder::llama(8192).without("tokenizer.chat_template"), "chat template"),
            (Builder::llama(8192).string("tokenizer.chat_template", "  \n"), "chat template"),
            (Builder::llama(8192).typed("split.count", 2, &3_u16.to_le_bytes()), "nhiều file"),
            (Builder::llama(8192).string("general.architecture", "Llama!"), "kiến trúc"),
            (Builder::llama(8192).typed("general.alignment", 4, &48_u32.to_le_bytes()), "alignment"),
            (Builder::llama(8192).typed("x", 99, &[]), "chưa hỗ trợ"),
        ];
        for (index, (builder, expected)) in cases.into_iter().enumerate() {
            let error = inspect(&builder.write(folder.path(), &format!("{index}.gguf"))).unwrap_err().to_string();
            assert!(error.contains(expected), "case {index}: {error}");
        }
    }

    #[test]
    fn rejects_truncated_and_oversized_structures() {
        let folder = tempfile::tempdir().unwrap();
        let full = Builder::llama(8192).bytes();
        let cut = folder.path().join("cut.gguf");
        fs::write(&cut, full.get(..80).unwrap()).unwrap();
        assert!(matches!(inspect(&cut), Err(GgufError::Truncated)));

        // A string that claims more bytes than the metadata budget.
        let mut huge = Builder::llama(8192).bytes();
        huge.truncate(24);
        huge.extend_from_slice(&(MAX_STRING + 1).to_le_bytes());
        huge.resize(4096, 0);
        let path = folder.path().join("huge.gguf");
        fs::write(&path, huge).unwrap();
        assert!(inspect(&path).unwrap_err().to_string().contains("quá dài"));

        // Nested arrays deeper than the limit.
        let mut nested = Vec::new();
        for _ in 0..5 {
            nested.extend_from_slice(&ARRAY.to_le_bytes());
            nested.extend_from_slice(&1_u64.to_le_bytes());
        }
        let deep = Builder::llama(8192).typed("deep", ARRAY, &nested).write(folder.path(), "deep.gguf");
        assert!(inspect(&deep).unwrap_err().to_string().contains("lồng quá sâu"));

        let mut wrong = Builder::llama(8192).bytes();
        if let Some(version) = wrong.get_mut(4) {
            *version = 2;
        }
        let path = folder.path().join("v2.gguf");
        fs::write(&path, wrong).unwrap();
        assert!(matches!(inspect(&path), Err(GgufError::Version)));
    }

    #[test]
    fn duplicate_keys_are_rejected() {
        let folder = tempfile::tempdir().unwrap();
        let mut builder = Builder::llama(8192);
        builder.keys.push(("general.name".to_owned(), [STRING.to_le_bytes().to_vec(), text("again")].concat()));
        assert!(inspect(&builder.write(folder.path(), "dup.gguf")).unwrap_err().to_string().contains("trùng khóa"));
    }

    #[test]
    fn fingerprint_hashes_the_whole_file_and_honours_cancel() {
        let folder = tempfile::tempdir().unwrap();
        let path = Builder::llama(8192).write(folder.path(), "m.GGUF");
        let (gguf, _) = fingerprint(&path, &CancellationToken::new()).unwrap();
        assert_eq!(gguf.sha256, hex::encode(Sha256::digest(fs::read(&path).unwrap())));
        assert!(gguf.unchanged().unwrap());
        gguf.check().unwrap();

        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(matches!(fingerprint(&path, &cancel), Err(GgufError::Cancelled)));
        assert!(matches!(fingerprint(&folder.path().join("m.onnx"), &cancel), Err(GgufError::NotGgufFile)));
    }

    /// Only a real change latches a GGUF as stale: a read that fails for any
    /// other reason (access denied, a share briefly away) must stay retryable.
    #[test]
    fn only_a_missing_or_replaced_file_means_changed() {
        assert!(means_changed(&GgufError::Changed));
        assert!(means_changed(&GgufError::NotGgufFile));
        assert!(means_changed(&GgufError::Io(io::Error::from(io::ErrorKind::NotFound))));
        for kind in [io::ErrorKind::PermissionDenied, io::ErrorKind::TimedOut, io::ErrorKind::Other] {
            assert!(!means_changed(&GgufError::Io(io::Error::from(kind))), "{kind:?}");
        }

        let folder = tempfile::tempdir().unwrap();
        let path = Builder::llama(8192).write(folder.path(), "m.gguf");
        let (gguf, _) = fingerprint(&path, &CancellationToken::new()).unwrap();
        assert!(matches!(gguf.freshness(), Freshness::Unchanged));
        fs::write(&path, b"GGUF but a different length").unwrap();
        assert!(matches!(gguf.freshness(), Freshness::Changed));
        fs::remove_file(&path).unwrap();
        assert!(matches!(gguf.freshness(), Freshness::Changed));
    }

    #[cfg(windows)]
    #[test]
    fn pin_unchanged_blocks_overwrite_and_allows_concurrent_readers() {
        let folder = tempfile::tempdir().unwrap();
        let path = Builder::llama(8192).write(folder.path(), "m.gguf");
        let other = Builder::llama(8192).string("general.name", "other").write(folder.path(), "other.gguf");
        let (gguf, _) = fingerprint(&path, &CancellationToken::new()).unwrap();

        let pin = pin_unchanged(&gguf).unwrap();
        let mut reader = File::open(&path).unwrap();
        let mut magic = [0_u8; 4];
        reader.read_exact(&mut magic).unwrap();
        assert_eq!(&magic, b"GGUF");
        drop(reader);

        assert!(
            OpenOptions::new().write(true).open(&path).is_err(),
            "pin_unchanged must block concurrent write-open on Windows"
        );
        assert!(
            fs::rename(&other, &path).is_err(),
            "pin_unchanged must block concurrent rename-over-target on Windows"
        );
        pin.verify_still_unchanged().unwrap();

        drop(pin);
        fs::write(&path, b"overwritten-gguf-bytes").unwrap();
        assert!(
            matches!(pin_unchanged(&gguf), Err(GgufError::Changed)),
            "after dropping pin and overwriting GGUF, pin_unchanged must return Changed"
        );
    }

    #[test]
    fn architecture_names_allow_inner_hyphens_and_reject_invalid_or_unsafe() {
        let folder = tempfile::tempdir().unwrap();
        for arch in ["command-r", "gpt-oss", "qwen3_moe"] {
            let path = Builder::llama(8192)
                .without("llama.context_length")
                .string("general.architecture", arch)
                .typed(&format!("{arch}.context_length"), 4, &8192_u32.to_le_bytes())
                .write(folder.path(), &format!("{arch}.gguf"));
            let (header, _) = inspect(&path).unwrap();
            assert_eq!(header.architecture, arch);
            assert_eq!(header.context_length, 8192);
        }

        let long = "a".repeat(65);
        for (index, bad) in ["-llama", "llama-", "Llama", "llama.cpp", long.as_str()].into_iter().enumerate() {
            let path = Builder::llama(8192)
                .without("llama.context_length")
                .string("general.architecture", bad)
                .typed(&format!("{bad}.context_length"), 4, &8192_u32.to_le_bytes())
                .write(folder.path(), &format!("bad-{index}.gguf"));
            let err = inspect(&path).unwrap_err().to_string();
            assert!(err.contains("kiến trúc"), "case {bad}: {err}");
        }

        let hrm_path = Builder::llama(8192)
            .without("llama.context_length")
            .string("general.architecture", "hrm_text")
            .typed("hrm_text.context_length", 4, &8192_u32.to_le_bytes())
            .write(folder.path(), "hrm.gguf");
        let (header, _) = inspect(&hrm_path).unwrap();
        assert_eq!(header.architecture, "hrm_text");
        assert_eq!(header.context_length, 8192);
    }
}
