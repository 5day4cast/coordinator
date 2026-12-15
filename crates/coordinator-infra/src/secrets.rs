use anyhow::anyhow;
use bitcoin::secp256k1::SecretKey as BitcoinSecretKey;
use dlctix::musig2::secp256k1::SecretKey as DlctixSecretKey;
use log::warn;
use pem_rfc7468::{decode_vec, encode_string};
use rand::RngCore;
use std::{
    fs::OpenOptions,
    io::{self, Read, Write},
    path::Path,
};
use zeroize::Zeroizing;

/// PEM for a 32-byte secp256k1 key is ~115 bytes; reject anything unexpectedly large.
const MAX_KEY_FILE_BYTES: u64 = 1024;

pub trait SecretKeyHandler: Sized {
    fn generate() -> Self;
    fn from_slice(data: &[u8]) -> Result<Self, anyhow::Error>;
    fn secret_bytes(&self) -> [u8; 32];
}

impl SecretKeyHandler for BitcoinSecretKey {
    fn generate() -> Self {
        let mut bytes = Zeroizing::new([0u8; 32]);
        rand::rng().fill_bytes(&mut *bytes);
        // Loop until we get valid key bytes (extremely rare to fail)
        loop {
            if let Ok(key) = BitcoinSecretKey::from_slice(&*bytes) {
                return key;
            }
            rand::rng().fill_bytes(&mut *bytes);
        }
    }

    fn from_slice(data: &[u8]) -> Result<Self, anyhow::Error> {
        BitcoinSecretKey::from_slice(data).map_err(|e| anyhow!(e))
    }

    fn secret_bytes(&self) -> [u8; 32] {
        self.secret_bytes()
    }
}

impl SecretKeyHandler for DlctixSecretKey {
    fn generate() -> Self {
        let mut bytes = Zeroizing::new([0u8; 32]);
        rand::rng().fill_bytes(&mut *bytes);
        // Loop until we get valid key bytes (extremely rare to fail)
        loop {
            if let Ok(key) = DlctixSecretKey::from_byte_array(*bytes) {
                return key;
            }
            rand::rng().fill_bytes(&mut *bytes);
        }
    }

    fn from_slice(data: &[u8]) -> Result<Self, anyhow::Error> {
        let bytes: Zeroizing<[u8; 32]> = Zeroizing::new(
            data.try_into()
                .map_err(|_| anyhow!("Invalid secret key length"))?,
        );
        DlctixSecretKey::from_byte_array(*bytes).map_err(|e| anyhow!(e))
    }

    fn secret_bytes(&self) -> [u8; 32] {
        self.secret_bytes()
    }
}

pub fn get_key<T: SecretKeyHandler>(file_path: &str) -> Result<T, anyhow::Error> {
    if !is_pem_file(file_path) {
        return Err(anyhow!("Not a '.pem' file extension"));
    }

    match read_key(file_path) {
        Ok(key) => Ok(key),
        Err(err) if is_not_found(&err) => {
            let key = generate_new_key();
            match save_key(file_path, &key) {
                Ok(()) => Ok(key),
                Err(save_err) if is_already_exists(&save_err) => read_key(file_path),
                Err(save_err) => Err(save_err),
            }
        }
        Err(err) => Err(err),
    }
}

fn is_not_found(err: &anyhow::Error) -> bool {
    err.downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::NotFound)
}

fn is_already_exists(err: &anyhow::Error) -> bool {
    err.downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::AlreadyExists)
}

fn generate_new_key<T: SecretKeyHandler>() -> T {
    T::generate()
}

fn is_pem_file(file_path: &str) -> bool {
    Path::new(file_path).extension().and_then(|s| s.to_str()) == Some("pem")
}

fn read_key<T: SecretKeyHandler>(file_path: &str) -> Result<T, anyhow::Error> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = opts.open(file_path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(anyhow!("Key path {file_path} is not a regular file"));
    }
    if meta.len() > MAX_KEY_FILE_BYTES {
        return Err(anyhow!("Key file {file_path} exceeds maximum key size"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            // Tighten legacy 0644/group-readable files via the already-open O_NOFOLLOW fd.
            let private = std::fs::Permissions::from_mode(0o600);
            if let Err(chmod_err) = file.set_permissions(private) {
                if mode & 0o007 != 0 {
                    return Err(anyhow!(
                        "Key file {file_path} is world-readable (mode {mode:04o}) and could not be tightened: {chmod_err}"
                    ));
                }
                warn!(
                    "Key file {file_path} has group permissions (mode {mode:04o}) and could not be tightened: {chmod_err}"
                );
            } else {
                warn!("Tightened permissions on key file {file_path} from {mode:04o} to 0600");
            }
        }
    }

    let mut pem_data = Zeroizing::new(String::new());
    file.read_to_string(&mut pem_data)?;

    let (label, decoded_key) = decode_vec(pem_data.as_bytes()).map_err(|e| anyhow!(e))?;
    let decoded_key = Zeroizing::new(decoded_key);

    if label != "EC PRIVATE KEY" {
        return Err(anyhow!("Invalid key format"));
    }

    T::from_slice(&decoded_key)
}

fn save_key<T: SecretKeyHandler>(file_path: &str, key: &T) -> Result<(), anyhow::Error> {
    let secret = Zeroizing::new(key.secret_bytes());
    let pem = Zeroizing::new(
        encode_string("EC PRIVATE KEY", pem_rfc7468::LineEnding::LF, &*secret)
            .map_err(|e| anyhow!("Failed to encode key: {}", e))?,
    );

    let target = Path::new(file_path);
    let parent = target
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("key.pem");
    let mut suffix = [0u8; 8];
    rand::rng().fill_bytes(&mut suffix);
    let tmp_path = parent.join(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        hex::encode(suffix)
    ));

    let write_result = (|| -> io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(pem.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }

    match std::fs::hard_link(&tmp_path, target) {
        Ok(()) => {
            let _ = std::fs::remove_file(&tmp_path);
            #[cfg(unix)]
            if let Ok(dir) = std::fs::File::open(parent) {
                let _ = dir.sync_all();
            }
            Ok(())
        }
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_path);
            Err(err.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_key_creates_mode_0600_and_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("coordinator.pem");
        let path_str = path.to_str().unwrap();

        let created: BitcoinSecretKey = get_key(path_str).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::symlink_metadata(&path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "newly created key must be 0600");
        }
        let reloaded: BitcoinSecretKey = get_key(path_str).unwrap();
        assert_eq!(created.secret_bytes(), reloaded.secret_bytes());
    }

    #[cfg(unix)]
    #[test]
    fn get_key_refuses_symlinks_and_tightens_legacy_0644() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.pem");
        let link = dir.path().join("link.pem");
        let created: BitcoinSecretKey = get_key(real.to_str().unwrap()).unwrap();

        // Symlinked key path must be rejected (O_NOFOLLOW).
        symlink(&real, &link).unwrap();
        assert!(get_key::<BitcoinSecretKey>(link.to_str().unwrap()).is_err());

        // Legacy 0644 key is tightened in place via fd fchmod to 0600 on read.
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o644)).unwrap();
        let reloaded: BitcoinSecretKey = get_key(real.to_str().unwrap()).unwrap();
        assert_eq!(created.secret_bytes(), reloaded.secret_bytes());
        let mode = std::fs::symlink_metadata(&real)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "legacy 0644 key must be tightened to 0600");
    }

    #[cfg(unix)]
    #[test]
    fn get_key_atomic_publish_handles_readonly_dir_and_corrupt_pem_files() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("atomic.pem");
        let _created: BitcoinSecretKey = get_key(key_path.to_str().unwrap()).unwrap();
        let files: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(files.len(), 1, "no temporary key files left behind");

        // Read-only directory fails cleanly without leaving a partial key file.
        let ro_dir = dir.path().join("readonly");
        std::fs::create_dir(&ro_dir).unwrap();
        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let ro_key = ro_dir.join("coordinator.pem");
        let res = get_key::<BitcoinSecretKey>(ro_key.to_str().unwrap());
        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(res.is_err());
        assert!(!ro_key.exists(), "failed write must not leave partial .pem");

        // Empty, truncated, wrong-label, and oversized PEM files must fail closed.
        for (name, bytes) in [
            ("empty.pem", Vec::new()),
            (
                "truncated.pem",
                b"-----BEGIN EC PRIVATE KEY-----\nAAAA".to_vec(),
            ),
            (
                "wrong_label.pem",
                b"-----BEGIN PUBLIC KEY-----\nAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\n-----END PUBLIC KEY-----\n"
                    .to_vec(),
            ),
            ("oversized.pem", vec![b'A'; 4096]),
        ] {
            let p = dir.path().join(name);
            std::fs::write(&p, bytes).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert!(
                get_key::<BitcoinSecretKey>(p.to_str().unwrap()).is_err(),
                "{name} must fail closed instead of regenerating"
            );
        }
    }
}
