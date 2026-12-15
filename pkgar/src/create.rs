use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io::{Seek, SeekFrom, Write},
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
};

use pkgar_core::{
    Architecture, Entry, Header, HeaderFlags, Mode, Packaging, PublicKey, SecretKey,
    dryoc::classic::crypto_sign::crypto_sign_detached,
};

use crate::{
    Error, READ_WRITE_HASH_BUF_SIZE, Transaction,
    ext::{CountingWriter, DataWriter, EntryExt, copy_and_hash},
    wrap_io_err,
};

pub fn folder_entries<P>(base: P) -> Result<Vec<Entry>, Error>
where
    P: AsRef<Path>,
{
    let mut entries = Vec::new();
    folder_entries_inner(&base, &base, &mut entries)?;
    Ok(entries)
}

fn folder_entries_inner<P, Q>(base: P, path: Q, entries: &mut Vec<Entry>) -> Result<(), Error>
where
    P: AsRef<Path>,
    Q: AsRef<Path>,
{
    let base = base.as_ref();
    let path = path.as_ref();

    let mut read_dir = Vec::new();
    for entry_res in fs::read_dir(path).map_err(wrap_io_err!(path, "Reading entries"))? {
        let Ok(entry) = entry_res else {
            continue;
        };
        read_dir.push(entry);
    }

    read_dir.sort_by_key(|path| path.file_name());

    for entry in read_dir {
        let entry_path = entry.path();
        let metadata = entry
            .metadata()
            .map_err(wrap_io_err!(entry_path, "Getting entry metadata"))?;
        let entry_type = metadata.file_type();
        if entry_type.is_dir() {
            folder_entries_inner(base, entry_path, entries)?;
        } else {
            let Ok(relative) = entry_path.strip_prefix(base) else {
                continue;
            };
            let mode = Mode::new_file(
                metadata.permissions().mode(),
                entry_type.is_file(),
                entry_type.is_symlink(),
            )?;
            entries.push(Entry::new_uninit(relative.as_os_str().as_bytes(), mode)?);
        }
    }

    Ok(())
}

struct EncodedEntry<W> {
    /// the initialized-ish entry (offset is 0)
    entry: Entry,
    /// uncompressed file size
    unpacked_len: u64,
    /// compressed file buffer
    buffer: W,
}

type PoolEncodedEntry = EncodedEntry<Vec<u8>>;

enum EncodeMsg {
    Done(usize, Result<PoolEncodedEntry, Error>),
    WorkerFinished,
}

/// Utility to create pkgar files
pub struct PackageCreator {
    secret_key: SecretKey,
    public_key: PublicKey,
    source_path: PathBuf,
    flags: HeaderFlags,
    entries: Option<Vec<Entry>>,
    threads: usize,
}

impl PackageCreator {
    pub fn new(
        secret_key: SecretKey,
        public_key: PublicKey,
        source_path: impl AsRef<Path>,
    ) -> Self {
        let threads = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);

        Self {
            secret_key,
            public_key,
            source_path: source_path.as_ref().to_path_buf(),
            flags: HeaderFlags::latest(Architecture::Independent, Packaging::Uncompressed),
            entries: None,
            threads,
        }
    }

    pub fn from_secret_path(
        secret_path: impl AsRef<Path>,
        source_path: impl AsRef<Path>,
    ) -> Result<Self, Error> {
        let keyfile = pkgar_keys::get_skey(secret_path.as_ref())?;
        let Some(secret_key) = keyfile.secret_key() else {
            return Err(Error::Keys(pkgar_keys::Error::PassphraseRequired));
        };
        let Some(public_key) = keyfile.public_key() else {
            return Err(Error::Keys(pkgar_keys::Error::PassphraseRequired));
        };

        Ok(Self::new(secret_key, public_key, source_path))
    }

    pub fn flags(&mut self, flags: HeaderFlags) {
        self.flags = flags;
    }

    pub fn entries(&mut self, entries: Vec<Entry>) {
        self.entries = Some(entries);
    }

    pub fn threads(&mut self, threads: usize) {
        self.threads = threads.max(1);
    }

    fn encode_entry<W: Write>(
        source_path: &Path,
        packaging: Packaging,
        mut entry: Entry,
        writer_sink: W,
        buf: &mut [u8],
    ) -> Result<EncodedEntry<W>, Error> {
        let relative = entry.check_path()?;
        let path = source_path.join(relative);
        let mode = entry.mode().map_err(Error::from)?;

        let counting = CountingWriter::new(writer_sink);

        // uncompressed size, real size
        let (ulen, rlen, hash, returned_counting) = match mode.kind() {
            Mode::FILE => {
                let mut entry_file = fs::OpenOptions::new()
                    .read(true)
                    .open(&path)
                    .map_err(wrap_io_err!(path, "Opening entry data"))?;
                let rlen = entry_file
                    .metadata()
                    .map_err(wrap_io_err!(path, "Checking entry data size"))?
                    .len();

                let mut writer = DataWriter::new(packaging, counting, rlen)
                    .map_err(wrap_io_err!(path, "Writing entry data size"))?;
                let (ulen, hash) = copy_and_hash(&mut entry_file, &mut writer, buf)
                    .map_err(wrap_io_err!(path, "Writing data to archive"))?;
                let file = writer
                    .finish()
                    .map_err(wrap_io_err!(path, "Finalize archive"))?;
                (ulen, rlen, hash, file)
            }
            Mode::SYMLINK => {
                let destination =
                    fs::read_link(&path).map_err(wrap_io_err!(path, "Reading entry symlink"))?;
                let mut data = destination.as_os_str().as_bytes();
                let rlen = data.len() as u64;

                let mut writer = DataWriter::new(packaging, counting, rlen)
                    .map_err(wrap_io_err!(path, "Writing entry data size"))?;
                let (ulen, hash) = copy_and_hash(&mut data, &mut writer, buf)
                    .map_err(wrap_io_err!(path, "Writing data to archive"))?;
                let file = writer
                    .finish()
                    .map_err(wrap_io_err!(path, "Finalize archive"))?;
                (ulen, rlen, hash, file)
            }
            _ => {
                return Err(Error::from(pkgar_core::Error::InvalidMode(mode.bits())));
            }
        };

        if ulen != rlen {
            return Err(Error::LengthMismatch {
                actual: ulen,
                expected: rlen,
                path: Some(relative.into()),
            });
        }

        let (sink, clen) = returned_counting.into_inner();
        entry.init(hash.into(), 0, clen);

        Ok(EncodedEntry {
            entry,
            unpacked_len: rlen,
            buffer: sink,
        })
    }

    fn write_entry_direct(
        source_path: &Path,
        packaging: Packaging,
        entry: &mut Entry,
        archive_file: File,
        data_offset: &mut u64,
        buf: &mut [u8],
    ) -> Result<EncodedEntry<File>, Error> {
        let mut encoded = Self::encode_entry(source_path, packaging, *entry, archive_file, buf)?;

        encoded.entry.offset = *data_offset;
        *data_offset = data_offset
            .checked_add(encoded.entry.size)
            .ok_or(pkgar_core::Error::Overflow)
            .map_err(Error::from)?;
        *entry = encoded.entry;
        Ok(encoded)
    }

    pub fn build(mut self, archive_path: impl AsRef<Path>) -> Result<(), Error> {
        let archive_path = archive_path.as_ref();
        let mut entries = match self.entries.take() {
            Some(entries) => entries,
            None => folder_entries(&self.source_path)?,
        };

        let mut archive_file =
            File::create(archive_path).map_err(wrap_io_err!(archive_path, "Opening source"))?;

        // Create initial header
        let mut header = Header {
            signature: [0; 64],
            public_key: self.public_key,
            blake3: [0; 32],
            count: entries.len() as u32,
            flags: self.flags,
        };

        let data_start = header.total_size()? as u64;
        archive_file
            .seek(SeekFrom::Start(data_start))
            .map_err(wrap_io_err!(archive_path, "Seeking archive file"))?;

        //TODO: fallocate data_offset + data_size

        let mut header_hasher = blake3::Hasher::new();
        let use_parallel = self.threads > 1
            && entries.len() > 1
            && !matches!(self.flags.packaging(), Packaging::Uncompressed);

        // Stream each file, writing data and calculating b3sums
        archive_file = if use_parallel {
            self.write_entries_parallel(
                archive_path,
                archive_file,
                &mut entries,
                &mut header_hasher,
            )?
        } else {
            self.write_entries_serial(
                archive_path,
                archive_file,
                data_start,
                &mut entries,
                &mut header_hasher,
            )?
        };

        self.write_signed_header(
            archive_path,
            &mut archive_file,
            &mut header,
            &entries,
            header_hasher,
        )
    }

    fn write_entries_serial(
        &self,
        archive_path: &Path,
        mut archive_file: File,
        data_start: u64,
        entries: &mut [Entry],
        header_hasher: &mut blake3::Hasher,
    ) -> Result<File, Error> {
        let mut buf = vec![0; READ_WRITE_HASH_BUF_SIZE];
        let mut seen_blobs: HashMap<([u8; 32], u64, u64), u64> = HashMap::new();
        let mut data_offset: u64 = 0;

        for entry in entries {
            let before_offset = data_offset;
            let encoded_entry = Self::write_entry_direct(
                &self.source_path,
                self.flags.packaging(),
                entry,
                archive_file,
                &mut data_offset,
                &mut buf,
            )?;
            archive_file = encoded_entry.buffer;

            let blob_key = (entry.blake3, encoded_entry.unpacked_len, entry.size);
            if let Some(&existing_offset) = seen_blobs.get(&blob_key) {
                // duplicate file, seek back
                data_offset = before_offset;
                entry.offset = existing_offset;
                let rewind = i64::try_from(entry.size)
                    .map_err(|_| Error::from(pkgar_core::Error::Overflow))?;
                archive_file
                    .seek(SeekFrom::Current(-rewind))
                    .map_err(wrap_io_err!(archive_path, "Seeking back duplicate entry"))?;
            } else {
                seen_blobs.insert(blob_key, entry.offset());
            };

            header_hasher.update_rayon(bytemuck::bytes_of(entry));
        }

        let final_len = data_start
            .checked_add(data_offset)
            .ok_or(pkgar_core::Error::Overflow)
            .map_err(Error::from)?;
        archive_file
            .set_len(final_len)
            .map_err(wrap_io_err!(archive_path, "Truncating archive"))?;

        Ok(archive_file)
    }

    fn write_entries_parallel(
        &self,
        archive_path: &Path,
        mut archive_file: File,
        entries: &mut [Entry],
        header_hasher: &mut blake3::Hasher,
    ) -> Result<File, Error> {
        let num_workers = self.threads.min(entries.len());
        let mut tx = Transaction::new();
        tx.set_threads(num_workers);

        let shared_entries: Arc<[Entry]> = Arc::from(entries.to_vec());
        let archive_path = Arc::new(archive_path.to_path_buf());
        let source_path = Arc::new(self.source_path.clone());
        let packaging = self.flags.packaging();
        let next_idx = Arc::new(AtomicUsize::new(0));
        let aborted = Arc::new(AtomicBool::new(false));
        let (msg_tx, msg_rx) = mpsc::sync_channel::<EncodeMsg>(num_workers * 2);
        let pool = tx.ensure_pool();

        for _ in 0..num_workers {
            let shared_entries = Arc::clone(&shared_entries);
            let source_path = Arc::clone(&source_path);
            let next_idx = Arc::clone(&next_idx);
            let aborted = Arc::clone(&aborted);
            let msg_tx = msg_tx.clone();

            pool.execute(move || {
                let mut buf = vec![0; READ_WRITE_HASH_BUF_SIZE];
                loop {
                    if aborted.load(Ordering::Relaxed) {
                        break;
                    }
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    let Some(entry) = shared_entries.get(idx).copied() else {
                        break;
                    };

                    let res =
                        Self::encode_entry(&source_path, packaging, entry, Vec::new(), &mut buf);
                    let is_err = res.is_err();
                    if is_err {
                        aborted.store(true, Ordering::Relaxed);
                    }
                    if msg_tx.send(EncodeMsg::Done(idx, res)).is_err() || is_err {
                        break;
                    }
                }
                let _ = msg_tx.send(EncodeMsg::WorkerFinished);
            });
        }
        drop(msg_tx);

        let mut finished_workers = 0usize;
        let mut pending: BTreeMap<usize, EncodedEntry<Vec<u8>>> = BTreeMap::new();
        let mut next_to_write = 0usize;
        let mut data_offset: u64 = 0;
        let mut seen_blobs: HashMap<([u8; 32], u64, u64), u64> = HashMap::new();

        while finished_workers < num_workers {
            match msg_rx.recv() {
                Ok(EncodeMsg::WorkerFinished) => {
                    finished_workers += 1;
                }
                Ok(EncodeMsg::Done(idx, Ok(encoded))) => {
                    pending.insert(idx, encoded);
                    while let Some(ready) = pending.remove(&next_to_write) {
                        let blob_key = (ready.entry.blake3, ready.unpacked_len, ready.entry.size);
                        let entry_offset = if let Some(&existing_offset) = seen_blobs.get(&blob_key)
                        {
                            // duplicate file
                            drop(ready.buffer);
                            existing_offset
                        } else {
                            archive_file
                                .write_all(&ready.buffer)
                                .map_err(wrap_io_err!(archive_path, "Writing compressed entry"))?;
                            drop(ready.buffer);

                            let new_offset = data_offset;
                            seen_blobs.insert(blob_key, new_offset);
                            data_offset = data_offset
                                .checked_add(ready.entry.size)
                                .ok_or(pkgar_core::Error::Overflow)
                                .map_err(Error::from)?;
                            new_offset
                        };

                        let mut entry = ready.entry;
                        entry.offset = entry_offset;
                        header_hasher.update_rayon(bytemuck::bytes_of(&entry));
                        entries[next_to_write] = entry;
                        next_to_write += 1;
                    }
                }
                Ok(EncodeMsg::Done(_, Err(err))) => {
                    aborted.store(true, Ordering::Relaxed);
                    drop(msg_rx);
                    return Err(err);
                }
                Err(_) => break,
            }
        }

        Ok(archive_file)
    }

    fn write_signed_header(
        &self,
        archive_path: &Path,
        archive_file: &mut File,
        header: &mut Header,
        entries: &[Entry],
        header_hasher: blake3::Hasher,
    ) -> Result<(), Error> {
        header
            .blake3
            .copy_from_slice(header_hasher.finalize().as_bytes());

        //TODO: ensure file size matches

        let mut signature = [0; 64];
        crypto_sign_detached(
            &mut signature,
            &bytemuck::bytes_of(header)[64..],
            &self.secret_key,
        )
        .map_err(pkgar_core::Error::Dryoc)?;
        header.signature.copy_from_slice(&signature);

        // Write archive header
        archive_file.seek(SeekFrom::Start(0)).map_err(wrap_io_err!(
            archive_path.to_path_buf(),
            "Seeking archive_file back to 0"
        ))?;

        archive_file
            .write_all(bytemuck::bytes_of(header))
            .map_err(wrap_io_err!(archive_path.to_path_buf(), "Writing header"))?;

        // Write each entry header
        for entry in entries {
            let _ = entry.check_path()?;
            archive_file
                .write_all(bytemuck::bytes_of(entry))
                .map_err(wrap_io_err!(archive_path.to_path_buf(), "Writing entry"))?;
        }

        archive_file
            .flush()
            .map_err(wrap_io_err!("Flushing archive"))?;

        Ok(())
    }
}
