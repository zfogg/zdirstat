use std::{
    fs::{self, File, FileTimes, OpenOptions},
    io::{self, ErrorKind, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use super::snapshot::{days_ago, reference_time};

pub const SPARSE_BYTES: u64 = 8 * 1024 * 1024;
pub const WIDE_NAME: &str = "界-e\u{301}.txt";
pub const HOSTILE_NAME: &str = "line\n\x1b[31m.txt";

pub struct DisposableTree {
    temp: TempDirectory,
    pub hard_link: bool,
    pub sparse: bool,
}

impl DisposableTree {
    pub fn new() -> io::Result<Self> {
        Self::new_in(&std::env::temp_dir())
    }

    pub fn new_in(base: &Path) -> io::Result<Self> {
        let temp = TempDirectory::new(base)?;
        let root = temp.0.join("tree");
        let nested = root.join("mixed");
        let adjacent = root.join("adjacent");
        fs::create_dir_all(&nested)?;
        fs::create_dir(&adjacent)?;
        fs::create_dir(temp.0.join("empty"))?;

        let old = nested.join("old.dat");
        write_file(&old, &[1; 4096], days_ago(45))?;
        write_file(
            &nested.join(WIDE_NAME),
            &[2],
            reference_time() - Duration::from_secs(60),
        )?;
        write_file(&adjacent.join("day.txt"), &[3; 32], days_ago(1))?;
        write_file(&adjacent.join("month.txt"), &[4; 32], days_ago(30))?;

        let sparse = sparse_file(&root.join("sparse.dat"))?;
        let hard_link = match fs::hard_link(old, root.join("old-link.dat")) {
            Ok(()) => true,
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::Unsupported | ErrorKind::PermissionDenied
                ) || cfg!(windows) && matches!(error.raw_os_error(), Some(1 | 50)) =>
            {
                false
            }
            Err(error) => return Err(error),
        };

        #[cfg(unix)]
        write_file(&root.join(HOSTILE_NAME), &[5; 8], days_ago(31))?;

        Ok(Self {
            temp,
            hard_link,
            sparse,
        })
    }

    pub fn root(&self) -> PathBuf {
        self.temp.0.join("tree")
    }

    pub fn empty_root(&self) -> PathBuf {
        self.temp.0.join("empty")
    }

    pub fn expected_file_bytes(&self) -> u64 {
        SPARSE_BYTES + 4096 + 1 + 64 + if cfg!(unix) { 8 } else { 0 }
    }
}

fn write_file(path: &Path, contents: &[u8], modified: SystemTime) -> io::Result<()> {
    let mut file = File::create_new(path)?;
    file.write_all(contents)?;
    file.set_times(FileTimes::new().set_modified(modified))
}

fn sparse_file(path: &Path) -> io::Result<bool> {
    drop(File::create_new(path)?);

    #[cfg(windows)]
    {
        // NTFS requires the sparse flag before seeking past EOF.
        let _ = std::process::Command::new("fsutil.exe")
            .args(["sparse", "setflag"])
            .arg(path)
            .output();
    }

    let mut file = OpenOptions::new().write(true).open(path)?;
    file.seek(SeekFrom::Start(SPARSE_BYTES - 1))?;
    file.write_all(&[1])?;
    file.set_times(FileTimes::new().set_modified(days_ago(31)))?;
    file.sync_all()?;
    let metadata = file.metadata()?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(metadata.blocks() * 512 < metadata.len())
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_SPARSE_FILE: u32 = 0x200;
        Ok(metadata.file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE != 0)
    }
}

struct TempDirectory(PathBuf);

impl TempDirectory {
    fn new(base: &Path) -> io::Result<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        loop {
            let serial = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!(
                "zdirstat-m1-{}-{time}-{serial}",
                std::process::id()
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
    }
}

impl Drop for TempDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
