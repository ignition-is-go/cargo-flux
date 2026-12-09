//! Content-addressed snapshots: a small manifest per key, file contents in
//! shared immutable packs.
//!
//! A pack is a run of independently zstd-compressed blobs, named by the
//! SHA-256 of its bytes. Each manifest entry names the pack, offset and length
//! of its blob, so restore fetches exactly the byte ranges it lacks. Save
//! learns which blobs the store already holds from the manifest this checkout
//! last restored or saved, after checking that its packs still exist; every
//! other blob goes into new packs. A tree that did not change uploads only its
//! manifest.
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
/// Compressed bytes held in memory while restoring.
const FETCH_BYTES: u64 = 256 * 1024 * 1024;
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

/// Blobs of the reference manifest whose packs still exist.
fn known_blobs(root: &Path, remote: &Remote, paths: &[PathBuf]) -> Result<BTreeMap<String, Blob>> {
    let Ok(bytes) = fs::read(reference_file(root, paths)?) else {
        return Ok(BTreeMap::new());
    };
    let Ok(reference) = serde_json::from_slice::<Snapshot>(&bytes) else {
        return Ok(BTreeMap::new());
    };
    let packs = reference
        .files
        .values()
        .map(|entry| entry.blob.pack.clone())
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
    let Some(bytes) = Remote::open(root, store)?.get(&manifest_name(key)?)? else {
        return Ok(None);
    };
    ensure!(
        bytes.len() as u64 <= 64 * 1024 * 1024,
        "oversized storage manifest"
    );
    let mut json = Vec::new();
    zstd::stream::Decoder::new(&bytes[..])?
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
    Ok(Some(serde_json::from_slice(&json)?))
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

/// Download every blob in `needed` into `stage/<digest>`, verified.
fn download(remote: &Remote, stage: &Path, needed: &BTreeMap<String, Blob>) -> Result<u64> {
    let ranges = coalesce(&needed.values().collect::<Vec<_>>());
    let mut by_pack: BTreeMap<&str, Vec<(&String, &Blob)>> = BTreeMap::new();
    for (digest, blob) in needed {
        by_pack.entry(&blob.pack).or_default().push((digest, blob));
    }
    let mut requests = ranges.into_iter().collect::<Vec<_>>();
    let mut downloaded = 0;
    while !requests.is_empty() {
        let mut take = 0;
        let mut bytes = 0;
        while take < requests.len() && (take == 0 || bytes < FETCH_BYTES) {
            bytes += requests[take]
                .1
                .iter()
                .map(|range| range.end - range.start)
                .sum::<u64>();
            take += 1;
        }
        let batch = requests.drain(..take).collect::<Vec<_>>();
        let named = batch
            .iter()
            .map(|(pack, ranges)| (pack_name(pack), ranges.clone()))
            .collect::<Vec<_>>();
        let fetched = remote.get_ranges(&named)?;
        let missing = fetched.iter().filter(|bytes| bytes.is_none()).count();
        if missing > 0 {
            return Err(Unusable(format!("{missing} packs are missing")).into());
        }
        downloaded += bytes;
        let work = batch
            .iter()
            .zip(fetched)
            .flat_map(|((pack, ranges), fetched)| {
                let fetched = fetched.expect("missing packs returned above");
                by_pack[pack.as_str()].iter().map(move |(digest, blob)| {
                    let index = ranges
                        .iter()
                        .position(|range| {
                            range.start <= blob.offset && blob.offset + blob.length <= range.end
                        })
                        .expect("coalesced ranges cover every blob");
                    let start = (blob.offset - ranges[index].start) as usize;
                    (
                        (*digest).clone(),
                        fetched[index].slice(start..start + blob.length as usize),
                    )
                })
            })
            .collect::<Vec<_>>();
        parallel_map(&work, |(digest, bytes)| {
            let actual =
                write_sparse(&stage.join(digest), zstd::stream::Decoder::new(&bytes[..])?)?;
            ensure!(actual == *digest, "storage checksum mismatch");
            Ok(())
        })?;
    }
    Ok(downloaded)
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
    phase("apply", started);
    Ok(())
}

/// Delete manifests older than `max_age`, then packs no manifest references
/// that are older than `grace`. The grace period protects packs a running
/// save has uploaded but not yet referenced from a manifest.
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
        let Some(bytes) = remote.get(&name)? else {
            continue;
        };
        let snapshot: Snapshot = serde_json::from_reader(zstd::stream::Decoder::new(&bytes[..])?)
            .with_context(|| format!("unreadable storage manifest {name}"))?;
        live.extend(snapshot.files.into_values().map(|entry| entry.blob.pack));
        kept += 1;
    }
    // A pack becomes deletable only `grace` after GC first saw it
    // unreferenced, so a save that just reused it can still publish.
    let first_seen: BTreeMap<String, u64> = remote
        .get(LEDGER)?
        .map(|bytes| serde_json::from_slice(&bytes))
        .transpose()?
        .unwrap_or_default();
    let seconds = now.duration_since(std::time::UNIX_EPOCH)?.as_secs();
    let mut ledger = BTreeMap::new();
    let mut deletable = Vec::new();
    for (name, modified) in remote.list("cas/packs")? {
        let pack = name.rsplit('/').next().unwrap_or_default().to_owned();
        if live.contains(&pack) {
            continue;
        }
        let since = first_seen.get(&pack).copied().unwrap_or(seconds);
        if older(modified, grace) && seconds.saturating_sub(since) >= grace.as_secs() {
            deletable.push(name);
        } else {
            ledger.insert(pack, since);
        }
    }
    let unreferenced = ledger.len() + deletable.len();
    let deleted = deletable.len();
    if !dry_run {
        remote.put(LEDGER, serde_json::to_vec(&ledger)?)?;
        for name in deletable {
            remote.delete(&name)?;
        }
    }
    let verb = if dry_run { "would delete" } else { "deleted" };
    println!(
        "storage gc: {kept} manifests kept, {verb} {expired} expired manifests; {} packs live, {verb} {deleted} of {unreferenced} unreferenced packs",
        live.len()
    );
    Ok(())
}
