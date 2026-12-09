//! Content-addressed snapshots: a small manifest per key, file contents in
//! shared immutable packs.
//!
//! A pack is a run of independently zstd-compressed blobs, named by the
//! SHA-256 of its bytes. Each manifest entry names the pack, offset and length
//! of its blob, so restore fetches exactly the byte ranges it lacks. Save
//! learns which blobs the store already holds from the manifest this checkout
//! last restored or saved, after checking that its packs still exist and GC
//! has not marked them for deletion; every other blob goes into new packs. A
//! tree that did not change uploads only its manifest.
use super::hashes::{Hashes, Stamp};
use super::remote::Remote;
use super::*;
use std::ops::Range;

pub(super) const VERSION: u32 = 3;
/// When GC first saw each unreferenced pack.
const LEDGER: &str = "cas/unreferenced.json";
/// Blobs are grouped until a pack holds this many uncompressed bytes. Larger
/// packs mean fewer requests per save; smaller ones waste less when GC keeps a
/// pack alive for one referenced blob.
const PACK_BYTES: u64 = 64 * 1024 * 1024;
/// Ranges of one pack closer than this are fetched as one request.
const RANGE_GAP: u64 = 1024 * 1024;
/// Fetched parts queued per range ahead of its decoder.
const QUEUED_PARTS: usize = 2;
/// Present while a restore is changing outputs in place. Its paths are a mix
/// of two snapshots until the restore finishes.
const RESTORING: &str = ".flux/storage/restoring.json";
const ZERO_BLOCK: usize = 4096;
/// Bound on a pack an untrusted manifest may point into.
const MAX_PACK: u64 = 1 << 40;
const MAX_MANIFEST: u64 = 1024 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub(super) struct Snapshot {
    version: u32,
    key: String,
    paths: Vec<PathBuf>,
    directories: BTreeMap<PathBuf, u32>,
    files: BTreeMap<PathBuf, Entry>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    digest: String,
    seconds: u64,
    nanos: u32,
    mode: u32,
    footprint: space::Footprint,
    blob: Blob,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Blob {
    pack: String,
    offset: u64,
    length: u64,
}

/// A snapshot this binary cannot use: it names packs the store no longer
/// holds, such as after garbage collection, or a newer manifest format.
/// Optional restores treat it as a miss and try the next key.
#[derive(Debug)]
pub(crate) struct Unusable(String);

impl std::fmt::Display for Unusable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "unusable storage snapshot: {}", self.0)
    }
}

impl std::error::Error for Unusable {}

pub(super) fn manifest_name(key: &str) -> Result<String> {
    Ok(object_key(key)?.replacen("objects/v2/", "objects/v3/", 1))
}

fn pack_name(pack: &str) -> String {
    format!("cas/packs/{pack}")
}

/// The manifest this checkout last restored or saved for `paths`.
fn reference_file(root: &Path, paths: &[PathBuf]) -> Result<PathBuf> {
    let identity = Sha256::digest(serde_json::to_vec(paths)?);
    Ok(root.join(format!(".flux/storage/reference/{identity:x}.json")))
}

fn remember(root: &Path, snapshot: &Snapshot) -> Result<()> {
    let file = reference_file(root, &snapshot.paths)?;
    let parent = file.parent().context("reference parent")?;
    fs::create_dir_all(parent)?;
    let mut pending = tempfile::NamedTempFile::new_in(parent)?;
    pending.write_all(&serde_json::to_vec(snapshot)?)?;
    pending.persist(file)?;
    Ok(())
}

#[cfg(unix)]
fn mode(metadata: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o777
}

#[cfg(not(unix))]
fn mode(metadata: &fs::Metadata) -> u32 {
    if metadata.permissions().readonly() {
        0o444
    } else {
        0o644
    }
}

fn set_mode(path: &Path, mode: u32) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o777))?;
    }
    #[cfg(not(unix))]
    {
        let mut permissions = fs::metadata(path)?.permissions();
        permissions.set_readonly(mode & 0o222 == 0);
        fs::set_permissions(path, permissions)?;
    }
    Ok(())
}

/// Hash while reading, so a blob is never published under a stale digest.
struct Hashing<R> {
    inner: R,
    hash: Sha256,
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(bytes)?;
        self.hash.update(&bytes[..read]);
        Ok(read)
    }
}

struct Local {
    stamp: Option<Stamp>,
    digest: String,
    seconds: u64,
    nanos: u32,
    mode: u32,
    footprint: space::Footprint,
}

fn inspect(root: &Path, hashes: &Hashes, path: &Path) -> Result<Local> {
    let absolute = root.join(path);
    let metadata = fs::metadata(&absolute)?;
    let modified = metadata.modified()?.duration_since(std::time::UNIX_EPOCH)?;
    let (stamp, digest) = hashes.digest(root, path)?;
    Ok(Local {
        stamp,
        digest,
        seconds: modified.as_secs(),
        nanos: modified.subsec_nanos(),
        mode: mode(&metadata),
        footprint: space::Footprint::of(&absolute)?,
    })
}

fn unreferenced(remote: &Remote) -> Result<BTreeMap<String, u64>> {
    Ok(remote
        .get(LEDGER)?
        .map(|bytes| serde_json::from_slice(&bytes))
        .transpose()?
        .unwrap_or_default())
}

/// Blobs of the reference manifest whose packs still exist and are not
/// awaiting deletion. GC may delete a pack in its ledger at any moment, so
/// those blobs are uploaded again instead.
fn known_blobs(root: &Path, remote: &Remote, paths: &[PathBuf]) -> Result<BTreeMap<String, Blob>> {
    let Ok(bytes) = fs::read(reference_file(root, paths)?) else {
        return Ok(BTreeMap::new());
    };
    let Ok(reference) = serde_json::from_slice::<Snapshot>(&bytes) else {
        return Ok(BTreeMap::new());
    };
    let doomed = unreferenced(remote)?;
    let packs = reference
        .files
        .values()
        .map(|entry| entry.blob.pack.clone())
        .filter(|pack| !doomed.contains_key(pack))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let present = remote.exists(&packs.iter().map(|pack| pack_name(pack)).collect::<Vec<_>>())?;
    let present = packs
        .into_iter()
        .zip(present)
        .filter_map(|(pack, present)| present.then_some(pack))
        .collect::<BTreeSet<_>>();
    Ok(reference
        .files
        .into_values()
        .filter(|entry| present.contains(&entry.blob.pack))
        .map(|entry| (entry.digest, entry.blob))
        .collect())
}

struct Pack {
    file: tempfile::NamedTempFile,
    id: String,
    blobs: Vec<(String, Blob)>,
}

fn write_pack(root: &Path, files: &[(String, PathBuf)]) -> Result<Pack> {
    let mut file = tempfile::NamedTempFile::new()?;
    let mut blobs = Vec::new();
    let mut offset = 0;
    {
        let mut output = std::io::BufWriter::with_capacity(4 * 1024 * 1024, file.as_file_mut());
        for (digest, path) in files {
            let mut input = Hashing {
                inner: std::io::BufReader::with_capacity(
                    1024 * 1024,
                    fs::File::open(root.join(path))?,
                ),
                hash: Sha256::new(),
            };
            let mut counted = Counter {
                inner: &mut output,
                written: 0,
            };
            zstd::stream::copy_encode(&mut input, &mut counted, 1)?;
            let length = counted.written;
            ensure!(
                format!("{:x}", input.hash.finalize()) == *digest,
                "storage contents changed during upload preparation"
            );
            blobs.push((
                digest.clone(),
                Blob {
                    pack: String::new(),
                    offset,
                    length,
                },
            ));
            offset += length;
        }
        output.flush()?;
    }
    let id = super::digest(file.path())?;
    for (_, blob) in &mut blobs {
        blob.pack.clone_from(&id);
    }
    Ok(Pack { file, id, blobs })
}

struct Counter<W> {
    inner: W,
    written: u64,
}

impl<W: Write> Write for Counter<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(bytes)?;
        self.written += written as u64;
        Ok(written)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Group blobs into packs of about `PACK_BYTES`, largest first.
fn plan_packs(mut blobs: Vec<(u64, String, PathBuf)>) -> Vec<Vec<(String, PathBuf)>> {
    blobs.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.2.cmp(&b.2)));
    let mut packs: Vec<(u64, Vec<(String, PathBuf)>)> = Vec::new();
    for (size, digest, path) in blobs {
        match packs.last_mut() {
            Some((total, members)) if *total + size <= PACK_BYTES => {
                *total += size;
                members.push((digest, path));
            }
            _ => packs.push((size, vec![(digest, path)])),
        }
    }
    packs.into_iter().map(|(_, members)| members).collect()
}

pub(super) fn save(
    root: &Path,
    store: &Store,
    key: &str,
    paths: &[PathBuf],
    declared: &BTreeSet<PathBuf>,
    files: &BTreeSet<PathBuf>,
    include_empty_directories: bool,
) -> Result<()> {
    ensure!(
        !root.join(RESTORING).exists(),
        "an interrupted storage restore left the outputs untrusted; restore before saving"
    );
    let remote = Remote::open(root, store)?;
    let started = std::time::Instant::now();
    let mut hashes = Hashes::load(root);
    eprintln!(
        "storage hashing {} files ({} workers)",
        files.len(),
        hash_workers(files.len())
    );
    let locals = map_files(files, |path| inspect(root, &hashes, path))?;
    phase("hash", started);

    let started = std::time::Instant::now();
    let mut known = known_blobs(root, &remote, paths)?;
    let mut pending = BTreeMap::new();
    for (path, local) in &locals {
        if !known.contains_key(&local.digest) {
            pending
                .entry(local.digest.clone())
                .or_insert((local.footprint.length, path.clone()));
        }
    }
    let plan = plan_packs(
        pending
            .into_iter()
            .map(|(digest, (size, path))| (size, digest, path))
            .collect(),
    );
    let bytes = plan
        .iter()
        .flatten()
        .map(|(_, path)| locals[path].footprint.length)
        .sum::<u64>();
    eprintln!(
        "storage packing {} new blobs ({bytes} bytes) into {} packs; {} files reuse stored blobs",
        plan.iter().map(Vec::len).sum::<usize>(),
        plan.len(),
        locals
            .values()
            .filter(|local| known.contains_key(&local.digest))
            .count()
    );
    let packs = parallel_map(&plan, |members| write_pack(root, members))?;
    phase("compress", started);

    let started = std::time::Instant::now();
    let uploads = packs
        .iter()
        .map(|pack| (pack_name(&pack.id), pack.file.path().to_owned()))
        .collect::<Vec<_>>();
    let compressed = packs
        .iter()
        .map(|pack| pack.file.as_file().metadata().map(|meta| meta.len()))
        .sum::<std::io::Result<u64>>()?;
    eprintln!(
        "storage uploading {} packs, {compressed} compressed bytes",
        packs.len()
    );
    remote.put_files(&uploads)?;
    for pack in packs {
        known.extend(pack.blobs);
    }
    phase("upload", started);

    let started = std::time::Instant::now();
    // Recheck producer inputs: a snapshot of a tree mid-build is worse than none.
    let mut current = BTreeSet::new();
    for path in paths {
        collect(root, path, &mut current)?;
    }
    ensure!(
        current == *declared,
        "storage files changed during upload preparation"
    );
    map_files(files, |path| {
        ensure!(
            hashes.digest(root, path)?.1 == locals[path].digest,
            "storage contents changed during upload preparation"
        );
        Ok(())
    })?;
    phase("verify source", started);

    let mut directories = BTreeMap::new();
    for path in paths {
        directory_modes(root, path, &mut directories)?;
    }
    if !include_empty_directories {
        let mut retained = paths.iter().cloned().collect::<BTreeSet<_>>();
        for file in files {
            retained.extend(file.ancestors().skip(1).map(Path::to_owned));
        }
        directories.retain(|path, _| retained.contains(path));
    }
    let snapshot = Snapshot {
        version: VERSION,
        key: key.to_owned(),
        paths: paths.to_vec(),
        directories,
        files: locals
            .iter()
            .map(|(path, local)| {
                (
                    path.clone(),
                    Entry {
                        digest: local.digest.clone(),
                        seconds: local.seconds,
                        nanos: local.nanos,
                        mode: local.mode,
                        footprint: local.footprint.clone(),
                        blob: known[&local.digest].clone(),
                    },
                )
            })
            .collect(),
    };
    let manifest = zstd::encode_all(&serde_json::to_vec(&snapshot)?[..], 3)?;
    eprintln!("storage uploading {} byte manifest", manifest.len());
    let name = manifest_name(key)?;
    remote.put(&name, manifest)?;
    // A concurrent `storage gc` may have deleted a reused pack after it was
    // checked. Withdraw the manifest rather than publish a broken snapshot.
    let reused = snapshot
        .files
        .values()
        .map(|entry| pack_name(&entry.blob.pack))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    if remote.exists(&reused)?.contains(&false) {
        remote.delete(&name)?;
        let _ = fs::remove_file(reference_file(root, paths)?);
        anyhow::bail!("a stored pack was garbage-collected during this save; save again");
    }
    // Older releases read only the archive formats. Remove this key's archives
    // so they miss instead of restoring a stale snapshot of the same key.
    let v2 = format!("{}.tar", object_key(key)?);
    let archives = [v2.replacen("objects/v2/", "objects/", 1), v2];
    for (archive, present) in archives.iter().zip(remote.exists(&archives)?) {
        if present {
            remote.delete(archive)?;
        }
    }
    for (path, local) in locals {
        hashes.record(path, local.stamp, local.digest);
    }
    hashes.retain_only(paths, files);
    hashes.store(root)?;
    remember(root, &snapshot)
}

fn directory_modes(root: &Path, path: &Path, output: &mut BTreeMap<PathBuf, u32>) -> Result<()> {
    let metadata = fs::symlink_metadata(root.join(path))?;
    ensure!(!metadata.file_type().is_symlink(), "storage symlink");
    if metadata.is_dir() {
        output.insert(path.to_owned(), mode(&metadata));
        for child in fs::read_dir(root.join(path))? {
            directory_modes(root, &path.join(child?.file_name()), output)?;
        }
    }
    Ok(())
}

pub(super) fn fetch(root: &Path, store: &Store, key: &str) -> Result<Option<Snapshot>> {
    Remote::open(root, store)?
        .get(&manifest_name(key)?)?
        .map(|bytes| parse(&bytes))
        .transpose()
}

/// Decode a manifest; one newer than this binary is `Unusable`.
fn parse(bytes: &[u8]) -> Result<Snapshot> {
    ensure!(
        bytes.len() as u64 <= 64 * 1024 * 1024,
        "oversized storage manifest"
    );
    let mut json = Vec::new();
    zstd::stream::Decoder::new(bytes)?
        .take(MAX_MANIFEST + 1)
        .read_to_end(&mut json)?;
    ensure!(
        json.len() as u64 <= MAX_MANIFEST,
        "oversized storage manifest"
    );
    #[derive(Deserialize)]
    struct Format {
        version: u32,
    }
    let format: Format = serde_json::from_slice(&json)?;
    if format.version > VERSION {
        return Err(Unusable(format!(
            "manifest format {} is newer than {VERSION}",
            format.version
        ))
        .into());
    }
    Ok(serde_json::from_slice(&json)?)
}

fn validate(snapshot: &Snapshot, key: &str, paths: &[PathBuf]) -> Result<()> {
    ensure!(
        snapshot.version == VERSION && snapshot.key == key && snapshot.paths == paths,
        "storage identity or paths mismatch"
    );
    let declared = |path: &Path| paths.iter().any(|root| path.starts_with(root));
    for (file, entry) in &snapshot.files {
        relative(file)?;
        ensure!(declared(file), "undeclared storage output");
        ensure!(
            entry.digest.len() == 64 && is_hex(&entry.digest) && is_hex(&entry.blob.pack),
            "invalid storage digest"
        );
        ensure!(
            entry
                .blob
                .offset
                .checked_add(entry.blob.length)
                .is_some_and(|end| end < MAX_PACK)
                && entry.blob.length > 0,
            "invalid storage blob range"
        );
        let mut parent = file.parent();
        while let Some(directory) = parent.filter(|p| !p.as_os_str().is_empty()) {
            ensure!(
                !snapshot.files.contains_key(directory),
                "file ancestor collision"
            );
            parent = directory.parent();
        }
    }
    for directory in snapshot.directories.keys() {
        relative(directory)?;
        ensure!(declared(directory), "undeclared storage directory");
        ensure!(
            !snapshot.files.contains_key(directory),
            "file/directory collision"
        );
    }
    Ok(())
}

fn is_hex(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Write `bytes` leaving zero blocks as holes, as the archive format did.
fn write_sparse(path: &Path, mut input: impl Read) -> Result<String> {
    use std::io::{Seek, SeekFrom};
    let mut output = fs::File::create(path)?;
    let mut hash = Sha256::new();
    let mut block = vec![0; 1024 * 1024];
    let mut length = 0_u64;
    loop {
        let mut filled = 0;
        while filled < block.len() {
            let read = input.read(&mut block[filled..])?;
            if read == 0 {
                break;
            }
            filled += read;
        }
        if filled == 0 {
            break;
        }
        hash.update(&block[..filled]);
        for chunk in block[..filled].chunks(ZERO_BLOCK) {
            if chunk.iter().all(|byte| *byte == 0) {
                output.seek(SeekFrom::Current(chunk.len() as i64))?;
            } else {
                output.write_all(chunk)?;
            }
        }
        length += filled as u64;
    }
    output.set_len(length)?;
    Ok(format!("{:x}", hash.finalize()))
}

/// Merge each pack's blob ranges into as few requests as `RANGE_GAP` allows.
fn coalesce(blobs: &[&Blob]) -> BTreeMap<String, Vec<Range<u64>>> {
    let mut packs: BTreeMap<String, Vec<Range<u64>>> = BTreeMap::new();
    for blob in blobs {
        packs
            .entry(blob.pack.clone())
            .or_default()
            .push(blob.offset..blob.offset + blob.length);
    }
    for ranges in packs.values_mut() {
        ranges.sort_by_key(|range| range.start);
        let mut merged: Vec<Range<u64>> = Vec::new();
        for range in ranges.drain(..) {
            match merged.last_mut() {
                Some(last) if range.start <= last.end + RANGE_GAP => {
                    last.end = last.end.max(range.end);
                }
                _ => merged.push(range),
            }
        }
        *ranges = merged;
    }
    packs
}

/// The bytes of one coalesced range, read in order as parts arrive.
struct Parts {
    receiver: std::sync::mpsc::Receiver<bytes::Bytes>,
    current: bytes::Bytes,
}

impl Read for Parts {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        while self.current.is_empty() {
            match self.receiver.recv() {
                Ok(part) => self.current = part,
                Err(_) => return Ok(0),
            }
        }
        let read = output.len().min(self.current.len());
        output[..read].copy_from_slice(&self.current.split_to(read));
        Ok(read)
    }
}

/// Decode each blob of one range into `stage/<digest>`, verified.
fn unpack_range(
    stage: &Path,
    start: u64,
    blobs: &[(&String, &Blob)],
    mut parts: Parts,
) -> Result<()> {
    let mut position = start;
    for (digest, blob) in blobs {
        ensure!(blob.offset >= position, "overlapping storage blobs");
        let gap = blob.offset - position;
        ensure!(
            std::io::copy(&mut (&mut parts).take(gap), &mut std::io::sink())? == gap,
            "truncated storage range"
        );
        let mut frame = (&mut parts).take(blob.length);
        let actual = write_sparse(&stage.join(digest), zstd::stream::Decoder::new(&mut frame)?)?;
        ensure!(actual == **digest, "storage checksum mismatch");
        std::io::copy(&mut frame, &mut std::io::sink())?;
        ensure!(frame.limit() == 0, "truncated storage range");
        position = blob.offset + blob.length;
    }
    Ok(())
}

/// Download every blob in `needed` into `stage/<digest>`, verified.
///
/// Parts stream from the store into one decoder per range, so memory holds
/// the requests in flight plus `QUEUED_PARTS` per decoder, however large a
/// blob is.
fn download(remote: &Remote, stage: &Path, needed: &BTreeMap<String, Blob>) -> Result<u64> {
    use std::sync::{Mutex, atomic};
    let mut by_pack: BTreeMap<&str, Vec<(&String, &Blob)>> = BTreeMap::new();
    for (digest, blob) in needed {
        by_pack.entry(&blob.pack).or_default().push((digest, blob));
    }
    let mut ranges = Vec::new();
    for (pack, merged) in coalesce(&needed.values().collect::<Vec<_>>()) {
        let mut blobs = by_pack.remove(pack.as_str()).expect("coalesced pack");
        blobs.sort_by_key(|(_, blob)| blob.offset);
        let mut blobs = blobs.into_iter().peekable();
        for range in merged {
            let mut members = Vec::new();
            while let Some(member) = blobs.next_if(|(_, blob)| blob.offset < range.end) {
                members.push(member);
            }
            ranges.push((pack_name(&pack), range, members));
        }
    }
    let requests = ranges
        .iter()
        .map(|(name, range, _)| (name.clone(), range.clone()))
        .collect::<Vec<_>>();
    let (senders, receivers): (Vec<_>, Vec<_>) = ranges
        .iter()
        .map(|_| std::sync::mpsc::sync_channel(QUEUED_PARTS))
        .unzip();
    let receivers = receivers.into_iter().map(Some).collect::<Vec<_>>();
    let receivers = Mutex::new(receivers);
    let next = atomic::AtomicUsize::new(0);
    let stopped = atomic::AtomicBool::new(false);
    let failure = Mutex::new(None);
    let mut decoder_stopped = false;
    let fetched = std::thread::scope(|scope| {
        for _ in 0..hash_workers(ranges.len()) {
            scope.spawn(|| {
                while !stopped.load(atomic::Ordering::Relaxed) {
                    let index = next.fetch_add(1, atomic::Ordering::Relaxed);
                    let Some((_, range, blobs)) = ranges.get(index) else {
                        break;
                    };
                    let receiver = receivers.lock().expect("receivers")[index]
                        .take()
                        .expect("each range is taken once");
                    let parts = Parts {
                        receiver,
                        current: bytes::Bytes::new(),
                    };
                    if let Err(error) = unpack_range(stage, range.start, blobs, parts) {
                        stopped.store(true, atomic::Ordering::Relaxed);
                        failure.lock().expect("failure").get_or_insert(error);
                        // Unblock the fetcher if it waits on an untaken range.
                        for receiver in receivers.lock().expect("receivers").iter_mut() {
                            receiver.take();
                        }
                        break;
                    }
                }
            });
        }
        let mut senders = senders.into_iter().map(Some).collect::<Vec<_>>();
        let mut open = 0;
        let fetched = remote.get_ranges(&requests, |index, part| {
            // Close finished ranges first so their decoders can finish and
            // take up the range this part belongs to.
            for sender in &mut senders[open..index] {
                sender.take();
            }
            open = index;
            let sent = senders[index].as_ref().expect("open range").send(part);
            if sent.is_err() {
                decoder_stopped = true;
            }
            sent.map_err(|_| anyhow::anyhow!("storage decoder stopped"))
        });
        stopped.store(
            fetched.as_ref().map_or(true, |found| !found),
            atomic::Ordering::Relaxed,
        );
        drop(senders);
        fetched
    });
    let failure = failure.into_inner().expect("failure");
    match fetched {
        Ok(false) => Err(Unusable("a referenced pack is missing".into()).into()),
        Err(_) if decoder_stopped => Err(failure.expect("a decoder failed")),
        Err(error) => Err(error),
        Ok(true) => failure.map_or_else(
            || {
                Ok(requests
                    .iter()
                    .map(|(_, range)| range.end - range.start)
                    .sum())
            },
            Err,
        ),
    }
}

/// Delete the outputs an interrupted restore left half-written, so the next
/// restore fetches them in full instead of trusting mixed files.
pub(super) fn discard_interrupted(root: &Path) -> Result<()> {
    let marker = root.join(RESTORING);
    let Ok(bytes) = fs::read(&marker) else {
        return Ok(());
    };
    let paths: Vec<PathBuf> =
        serde_json::from_slice(&bytes).context("unreadable storage restore marker")?;
    validate_paths(&paths)?;
    eprintln!("storage discarding outputs of an interrupted restore");
    for path in &paths {
        let output = root.join(path);
        match fs::symlink_metadata(&output) {
            Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(&output)?,
            Ok(_) => fs::remove_file(&output)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
    }
    fs::remove_file(marker)?;
    Ok(())
}

/// Remove everything under `path` that the snapshot does not list.
fn prune(
    root: &Path,
    path: &Path,
    snapshot: &Snapshot,
    directories: &BTreeSet<PathBuf>,
) -> Result<()> {
    let absolute = root.join(path);
    let metadata = match fs::symlink_metadata(&absolute) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if metadata.is_dir() && directories.contains(path) {
        for child in fs::read_dir(&absolute)? {
            prune(root, &path.join(child?.file_name()), snapshot, directories)?;
        }
    } else if metadata.is_dir() {
        fs::remove_dir_all(&absolute)?;
    } else if !(metadata.is_file() && snapshot.files.contains_key(path)) {
        fs::remove_file(&absolute)?;
    }
    Ok(())
}

/// Make `paths` equal the snapshot, fetching only what differs locally.
pub(super) fn restore(
    root: &Path,
    store: &Store,
    snapshot: Snapshot,
    key: &str,
    paths: &[PathBuf],
    reserve: u64,
) -> Result<()> {
    validate(&snapshot, key, paths)?;
    for path in paths {
        let output = root.join(path);
        let parent = output.parent().context("storage output parent")?;
        let mut ancestor = parent;
        while !ancestor.exists() {
            ancestor = ancestor.parent().context("storage output ancestor")?;
        }
        ensure!(
            ancestor.canonicalize()?.starts_with(root),
            "storage output parent leaves workspace"
        );
        ensure!(
            !output
                .symlink_metadata()
                .is_ok_and(|metadata| metadata.file_type().is_symlink()),
            "refusing to replace symlink output"
        );
    }
    let started = std::time::Instant::now();
    let mut hashes = Hashes::load(root);
    let listed = snapshot.files.keys().cloned().collect::<BTreeSet<_>>();
    let kept = map_files(&listed, |path| {
        let entry = &snapshot.files[path];
        let Ok(metadata) = fs::symlink_metadata(root.join(path)) else {
            return Ok(false);
        };
        if !metadata.is_file() || metadata.len() != entry.footprint.length {
            return Ok(false);
        }
        Ok(hashes
            .digest(root, path)
            .is_ok_and(|(_, digest)| digest == entry.digest))
    })?;
    let mut needed = BTreeMap::new();
    for (path, entry) in &snapshot.files {
        if !kept[path] {
            needed
                .entry(entry.digest.clone())
                .or_insert_with(|| entry.blob.clone());
        }
    }
    eprintln!(
        "storage keeping {} matching files; fetching {} blobs",
        kept.values().filter(|kept| **kept).count(),
        needed.len()
    );
    phase("compare", started);

    let started = std::time::Instant::now();
    let stage = tempfile::tempdir_in(root)?;
    let block = fs2::allocation_granularity(stage.path())?.max(1);
    let required = snapshot
        .files
        .iter()
        .filter(|(path, _)| !kept[*path])
        .try_fold(0_u64, |total, (_, entry)| {
            total
                .checked_add(entry.footprint.required(block)?)
                .context("storage allocation overflow")
        })?;
    space::check(stage.path(), required, reserve)?;
    let remote = Remote::open(root, store)?;
    let bytes = download(&remote, stage.path(), &needed)?;
    let seconds = started.elapsed().as_secs_f64();
    eprintln!(
        "storage download: {bytes} bytes in {seconds:.2}s ({:.1} MiB/s)",
        bytes as f64 / (1024.0 * 1024.0) / seconds.max(0.001)
    );

    // Every blob is verified; only now are existing outputs changed.
    let started = std::time::Instant::now();
    let mut directories = snapshot
        .directories
        .keys()
        .cloned()
        .collect::<BTreeSet<_>>();
    for file in snapshot.files.keys() {
        directories.extend(
            file.ancestors()
                .skip(1)
                .filter(|path| !path.as_os_str().is_empty())
                .map(Path::to_owned),
        );
    }
    let marker = root.join(RESTORING);
    fs::create_dir_all(marker.parent().context("restore marker parent")?)?;
    fs::write(&marker, serde_json::to_vec(paths)?)?;
    for path in paths {
        prune(root, path, &snapshot, &directories)?;
    }
    for directory in &directories {
        fs::create_dir_all(root.join(directory))?;
    }
    let mut remaining = BTreeMap::<&str, usize>::new();
    for (path, entry) in &snapshot.files {
        if !kept[path] {
            *remaining.entry(&entry.digest).or_default() += 1;
        }
    }
    for (path, entry) in &snapshot.files {
        let output = root.join(path);
        if !kept[path] {
            let staged = stage.path().join(&entry.digest);
            let count = remaining.get_mut(entry.digest.as_str()).expect("counted");
            *count -= 1;
            // Cargo hard-links outputs; writing through a shared inode would
            // change the kept file it is linked to.
            if output.symlink_metadata().is_ok() {
                fs::remove_file(&output)?;
            }
            if *count == 0 {
                fs::rename(&staged, &output)?;
            } else {
                fs::copy(&staged, &output)?;
            }
        }
        set_mode(&output, entry.mode)?;
        set_modified(
            &output,
            std::time::UNIX_EPOCH + std::time::Duration::new(entry.seconds, entry.nanos),
        )?;
    }
    #[cfg(unix)]
    for (directory, mode) in snapshot.directories.iter().rev() {
        set_mode(&root.join(directory), *mode)?;
    }
    for (path, entry) in &snapshot.files {
        hashes.record(
            path.clone(),
            Stamp::of(&root.join(path))?,
            entry.digest.clone(),
        );
    }
    hashes.retain_only(paths, &listed);
    hashes.store(root)?;
    remember(root, &snapshot)?;
    fs::remove_file(marker)?;
    phase("apply", started);
    Ok(())
}

/// Packs a stored manifest references. A manifest GC cannot read, or one in a
/// newer format, aborts GC: its packs are unknown, so nothing is safe to delete.
fn manifest_packs(remote: &Remote, name: &str) -> Result<BTreeSet<String>> {
    let Some(bytes) = remote.get(name)? else {
        return Ok(BTreeSet::new());
    };
    let snapshot = parse(&bytes).with_context(|| format!("storage gc cannot read {name}"))?;
    Ok(snapshot
        .files
        .into_values()
        .map(|entry| entry.blob.pack)
        .collect())
}

/// Delete manifests older than `max_age`, then packs no manifest references
/// that are older than `grace`. The grace period protects packs a running
/// save has uploaded but not yet referenced from a manifest.
///
/// A save never reuses a pack in the ledger, and GC deletes only packs that
/// stayed in the ledger for `grace`. So a save that reuses a deletable pack
/// read the ledger before that pack entered it, and published either before
/// the final manifest listing, which spares the pack, or more than `grace`
/// later, which its own check after publishing catches.
pub(super) fn gc(
    root: &Path,
    store: &Store,
    max_age: Option<std::time::Duration>,
    grace: std::time::Duration,
    dry_run: bool,
) -> Result<()> {
    let remote = Remote::open(root, store)?;
    let now = std::time::SystemTime::now();
    let older = |modified: std::time::SystemTime, age: std::time::Duration| {
        now.duration_since(modified)
            .is_ok_and(|elapsed| elapsed > age)
    };
    let mut live = BTreeSet::new();
    let mut scanned = BTreeSet::new();
    let mut expired = 0;
    let mut kept = 0;
    for (name, modified) in remote.list("objects/v3")? {
        if max_age.is_some_and(|age| older(modified, age)) {
            expired += 1;
            if !dry_run {
                remote.delete(&name)?;
            }
            continue;
        }
        live.extend(manifest_packs(&remote, &name)?);
        scanned.insert((name, modified));
        kept += 1;
    }
    // A pack becomes deletable only `grace` after GC first saw it
    // unreferenced, so a save that just reused it can still publish.
    let first_seen = unreferenced(&remote)?;
    let seconds = now.duration_since(std::time::UNIX_EPOCH)?.as_secs();
    let mut ledger = BTreeMap::new();
    let mut deletable = BTreeMap::new();
    for (name, modified) in remote.list("cas/packs")? {
        let pack = name.rsplit('/').next().unwrap_or_default().to_owned();
        if live.contains(&pack) {
            continue;
        }
        let since = first_seen.get(&pack).copied().unwrap_or(seconds);
        if older(modified, grace) && seconds.saturating_sub(since) >= grace.as_secs() {
            deletable.insert(pack.clone(), name);
        }
        ledger.insert(pack, since);
    }
    // Manifests published during the scan may reuse a deletable pack.
    if !deletable.is_empty() {
        for (name, modified) in remote.list("objects/v3")? {
            if !scanned.contains(&(name.clone(), modified)) {
                for pack in manifest_packs(&remote, &name)? {
                    deletable.remove(&pack);
                    ledger.remove(&pack);
                }
            }
        }
    }
    let unreferenced = ledger.len();
    let deleted = deletable.len();
    if !dry_run {
        // Deletable packs stay in the ledger until gone, so no save reuses
        // one between this write and its deletion.
        remote.put(LEDGER, serde_json::to_vec(&ledger)?)?;
        for name in deletable.values() {
            remote.delete(name)?;
        }
    }
    let verb = if dry_run { "would delete" } else { "deleted" };
    println!(
        "storage gc: {kept} manifests kept, {verb} {expired} expired manifests; {} packs live, {verb} {deleted} of {unreferenced} unreferenced packs",
        live.len()
    );
    Ok(())
}
