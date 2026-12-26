//! redb 2 opens ordinary files read/write even for read transactions. Give
//! each reader a private copy-on-write view for redb's bookkeeping instead.
//! Only the touched ranges are copied; the database file is opened read-only.
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use parking_lot::Mutex;
use redb::StorageBackend;

use super::StorageError;

#[derive(Debug)]
struct View {
    file: File,
    original_len: u64,
    len: u64,
    writes: Vec<(u64, Vec<u8>)>,
}

#[derive(Debug)]
pub(super) struct Reader(Mutex<View>);

impl Reader {
    pub fn open(path: &Path) -> Result<Self, StorageError> {
        let file = File::open(path)?;
        fs2::FileExt::try_lock_shared(&file).map_err(|error| {
            if error.kind() == io::ErrorKind::WouldBlock {
                StorageError::from(redb::DatabaseError::DatabaseAlreadyOpen)
            } else {
                error.into()
            }
        })?;
        let len = file.metadata()?.len();
        if len == 0 {
            return Err(StorageError::Integrity("empty database file".into()));
        }
        Ok(Self(Mutex::new(View {
            file,
            original_len: len,
            len,
            writes: Vec::new(),
        })))
    }
}

impl StorageBackend for Reader {
    fn len(&self) -> io::Result<u64> {
        Ok(self.0.lock().len)
    }

    fn read(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        let mut view = self.0.lock();
        let end = offset
            .checked_add(len as u64)
            .filter(|end| *end <= view.len)
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        let mut result = vec![0; len];
        let count = end.min(view.original_len).saturating_sub(offset) as usize;
        if count > 0 {
            view.file.seek(SeekFrom::Start(offset))?;
            view.file.read_exact(&mut result[..count])?;
        }
        for (start, bytes) in &view.writes {
            let left = offset.max(*start);
            let right = end.min(*start + bytes.len() as u64);
            if left < right {
                result[(left - offset) as usize..(right - offset) as usize]
                    .copy_from_slice(&bytes[(left - start) as usize..(right - start) as usize]);
            }
        }
        Ok(result)
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        let mut view = self.0.lock();
        view.original_len = view.original_len.min(len);
        for (offset, bytes) in &mut view.writes {
            bytes.truncate(len.saturating_sub(*offset) as usize);
        }
        view.len = len;
        Ok(())
    }

    fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.0.lock().writes.push((offset, data.to_vec()));
        Ok(())
    }

    fn sync_data(&self, _: bool) -> io::Result<()> {
        Ok(())
    }
}
