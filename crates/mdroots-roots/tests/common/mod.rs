//! Helpers shared by the discovery test binaries; each uses a subset.
#![allow(dead_code)]

use std::path::PathBuf;

use mdroots_roots::probe::{FakeProbe, MountInfo};

pub fn p(s: &str) -> PathBuf {
    PathBuf::from(s)
}

pub fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| (*s).to_owned()).collect()
}

/// `n` files under `dir`, the first `md` of them notes.
pub fn files(mut f: FakeProbe, dir: &str, n: usize, md: usize) -> FakeProbe {
    for i in 0..n {
        let ext = if i < md { "md" } else { "txt" };
        f = f.file(format!("{dir}/f{i:04}.{ext}"), "");
    }
    f
}

/// A non-local EdenFS mount.
pub fn eden(dev: u64) -> MountInfo {
    MountInfo {
        fs_type: "edenfs:".into(),
        from: "edenfs".into(),
        local: false,
        dev,
    }
}

/// A local APFS mount.
pub fn local(dev: u64) -> MountInfo {
    MountInfo {
        fs_type: "apfs".into(),
        from: "/dev/disk".into(),
        local: true,
        dev,
    }
}
