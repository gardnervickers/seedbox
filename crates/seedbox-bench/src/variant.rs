//! Variants and the identity gate (DESIGN §6): every declared input of both
//! sides is hashed before any launch, and a pair that differs outside its
//! declared subject is refused.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::{self, Read},
    path::{Path, PathBuf},
};

/// One side of a comparison, read from a JSON file. Each tier uses its own
/// fields; a bench refuses to run when its tier's fields are missing.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Variant {
    pub name: String,
    /// P: the signed PV worker (the `seedbox` executable serves it).
    pub worker: Option<PathBuf>,
    /// P: kernel, init, command-line and progress.tar, as Factory::new loads them.
    pub pv_assets: Option<PathBuf>,
    /// C: the guest runtime run under drrun; defaults to pv-assets/progress.tar.
    pub progress_tar: Option<PathBuf>,
    /// C: the Colima image the static fixtures run in (any image works).
    #[serde(default = "default_image")]
    pub image: String,
    /// J: the `seedbox` executable whose server runs the project.
    pub seedbox: Option<PathBuf>,
    /// J: the server's SEEDBOX_ASSET_DIR (`<host arch>/driver-runtime.tar.gz`).
    pub asset_dir: Option<PathBuf>,
    /// P and G1: the progress budget; projects use 10,000.
    #[serde(default = "default_budget")]
    pub budget: u32,
    /// P and C: translator options added after the production ones.
    #[serde(default)]
    pub translator_options: Vec<String>,
    /// P: the realtime epoch every machine boots with.
    #[serde(default = "default_epoch")]
    pub epoch: u32,
    /// P: the CPU pricing factor (permille, 1000 nominal).
    #[serde(default = "default_factor")]
    pub factor: u32,
}
fn default_image() -> String {
    "cbench-steady:1".into()
}
fn default_budget() -> u32 {
    10_000
}
fn default_epoch() -> u32 {
    1_790_000_000
}
fn default_factor() -> u32 {
    1000
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum Tier {
    C,
    P,
    J,
}

impl Variant {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
    }
    pub fn require<'a>(&self, field: &'a Option<PathBuf>, name: &str) -> Result<&'a Path, String> {
        field
            .as_deref()
            .ok_or_else(|| format!("variant {}: {name} is required for this tier", self.name))
    }
    pub fn progress(&self) -> Result<PathBuf, String> {
        match (&self.progress_tar, &self.pv_assets) {
            (Some(path), _) => Ok(path.clone()),
            (None, Some(assets)) => Ok(assets.join("progress.tar")),
            _ => Err(format!(
                "variant {}: progress-tar or pv-assets is required",
                self.name
            )),
        }
    }
    /// Digests of every declared input the given tiers read, keyed by
    /// `tier/name`; `options`, `budget`, `epoch` and `factor` are plain values.
    pub fn identity(&self, tiers: &[Tier]) -> Result<BTreeMap<String, String>, String> {
        let mut id = BTreeMap::new();
        let file = |path: &Path| sha256_file(path).map_err(|e| format!("{}: {e}", path.display()));
        if tiers.contains(&Tier::C) || tiers.contains(&Tier::P) {
            id.insert("options".into(), self.translator_options.join(" "));
        }
        if tiers.contains(&Tier::C) {
            id.insert("c/progress.tar".into(), file(&self.progress()?)?);
            id.insert("c/image".into(), self.image.clone());
        }
        if tiers.contains(&Tier::P) {
            id.insert(
                "pv/worker".into(),
                file(self.require(&self.worker, "worker")?)?,
            );
            let assets = self.require(&self.pv_assets, "pv-assets")?;
            for name in ["kernel", "init", "command-line", "progress.tar", "mke2fs"] {
                let path = assets.join(name);
                if name != "mke2fs" || path.exists() {
                    id.insert(format!("pv/{name}"), file(&path)?);
                }
            }
            id.insert("budget".into(), self.budget.to_string());
            id.insert("epoch".into(), self.epoch.to_string());
            id.insert("factor".into(), self.factor.to_string());
        }
        if tiers.contains(&Tier::J) {
            id.insert(
                "j/seedbox".into(),
                file(self.require(&self.seedbox, "seedbox")?)?,
            );
            // The CLI reads SEEDBOX_ASSET_DIR/<host architecture>/.
            let dir = self
                .require(&self.asset_dir, "asset-dir")?
                .join(std::env::consts::ARCH);
            let arch = dir.join("architecture");
            id.insert("j/architecture".into(), file(&arch)?);
            let runtime = dir.join("driver-runtime.tar.gz");
            for (member, digest) in
                tar_members(&runtime).map_err(|e| format!("{}: {e}", runtime.display()))?
            {
                id.insert(format!("j/runtime/{member}"), digest);
            }
        }
        Ok(id)
    }
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Content digest of each regular member of a gzipped tar: a runtime that
/// differs only in `pv/aarch64/progress.tar` differs only in that key.
fn tar_members(path: &Path) -> io::Result<Vec<(String, String)>> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(std::fs::File::open(path)?));
    let mut out = vec![];
    for entry in archive.entries()? {
        let mut entry = entry?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let name = entry.path()?.to_string_lossy().into_owned();
        let mut hasher = Sha256::new();
        let mut buf = vec![0; 1 << 16];
        loop {
            let n = entry.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        out.push((name, hex::encode(hasher.finalize())));
    }
    Ok(out)
}

/// A key is covered by a subject entry when it is that entry or ends in
/// `/entry`: subject `progress.tar` covers `c/progress.tar`,
/// `pv/progress.tar` and `j/runtime/pv/aarch64/progress.tar`.
fn covered(key: &str, subject: &[String]) -> bool {
    subject
        .iter()
        .any(|s| key == s || key.ends_with(&format!("/{s}")))
}

/// The gate. Ok lists the differing keys, all inside the subject. With an
/// empty subject both sides must be identical (an A/A session); with a
/// subject, something under it must differ, or the comparison is of
/// identical inputs under a misleading name.
pub fn gate(
    a: &BTreeMap<String, String>,
    b: &BTreeMap<String, String>,
    subject: &[String],
) -> Result<Vec<String>, String> {
    let keys: std::collections::BTreeSet<&String> = a.keys().chain(b.keys()).collect();
    let differing: Vec<String> = keys
        .into_iter()
        .filter(|k| a.get(*k) != b.get(*k))
        .cloned()
        .collect();
    let undeclared: Vec<&String> = differing.iter().filter(|k| !covered(k, subject)).collect();
    if !undeclared.is_empty() {
        let list: Vec<String> = undeclared
            .iter()
            .map(|k| {
                let show = |m: &BTreeMap<String, String>| {
                    m.get(*k)
                        .map_or("absent".into(), |v| v.chars().take(16).collect::<String>())
                };
                format!("{k} (A {}, B {})", show(a), show(b))
            })
            .collect();
        return Err(format!(
            "refused: A and B differ outside the declared subject {subject:?}: {}",
            list.join(", ")
        ));
    }
    if !subject.is_empty() && differing.is_empty() {
        return Err(format!(
            "refused: nothing under the declared subject {subject:?} differs; for an A/A session declare no subject"
        ));
    }
    Ok(differing)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn assets(root: &Path, kernel: &[u8], progress: &[u8]) -> Variant {
        fs::create_dir_all(root).unwrap();
        fs::write(root.join("kernel"), kernel).unwrap();
        fs::write(root.join("init"), b"init").unwrap();
        fs::write(root.join("command-line"), b"rdinit=/init").unwrap();
        fs::write(root.join("progress.tar"), progress).unwrap();
        fs::write(root.join("worker"), b"worker").unwrap();
        Variant {
            name: root.display().to_string(),
            worker: Some(root.join("worker")),
            pv_assets: Some(root.to_owned()),
            progress_tar: None,
            image: default_image(),
            seedbox: None,
            asset_dir: None,
            budget: 10_000,
            translator_options: vec![],
            epoch: default_epoch(),
            factor: 1000,
        }
    }

    fn ids(a: &Variant, b: &Variant) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
        (
            a.identity(&[Tier::C, Tier::P]).unwrap(),
            b.identity(&[Tier::C, Tier::P]).unwrap(),
        )
    }

    #[test]
    fn a_declared_runtime_change_passes_and_is_listed() {
        let dir = tempfile::tempdir().unwrap();
        let a = assets(&dir.path().join("a"), b"kernel", b"progress-a");
        let b = assets(&dir.path().join("b"), b"kernel", b"progress-b");
        let (ia, ib) = ids(&a, &b);
        let diff = gate(&ia, &ib, &["progress.tar".into()]).unwrap();
        assert_eq!(diff, ["c/progress.tar", "pv/progress.tar"]);
    }

    #[test]
    fn a_mismatched_kernel_is_refused_before_any_launch() {
        // G8: the runner refuses a deliberately mismatched asset pair.
        let dir = tempfile::tempdir().unwrap();
        let a = assets(&dir.path().join("a"), b"kernel-1", b"progress-a");
        let b = assets(&dir.path().join("b"), b"kernel-2", b"progress-b");
        let (ia, ib) = ids(&a, &b);
        let error = gate(&ia, &ib, &["progress.tar".into()]).unwrap_err();
        assert!(error.contains("pv/kernel"), "{error}");
        assert!(!error.contains("progress.tar ("), "{error}");
    }

    #[test]
    fn options_budget_and_epoch_are_inputs_too() {
        let dir = tempfile::tempdir().unwrap();
        let a = assets(&dir.path().join("a"), b"k", b"p");
        let mut b = assets(&dir.path().join("b"), b"k", b"p");
        b.translator_options = vec!["-vr".into()];
        b.epoch += 1;
        let (ia, ib) = ids(&a, &b);
        let error = gate(&ia, &ib, &["options".into()]).unwrap_err();
        assert!(
            error.contains("epoch") && !error.contains("options ("),
            "{error}"
        );
        b.epoch = a.epoch;
        let (ia, ib) = ids(&a, &b);
        assert_eq!(gate(&ia, &ib, &["options".into()]).unwrap(), ["options"]);
    }

    #[test]
    fn identical_inputs_need_an_empty_subject() {
        let dir = tempfile::tempdir().unwrap();
        let a = assets(&dir.path().join("a"), b"k", b"p");
        let b = assets(&dir.path().join("b"), b"k", b"p");
        let (ia, ib) = ids(&a, &b);
        assert!(gate(&ia, &ib, &[]).unwrap().is_empty());
        assert!(gate(&ia, &ib, &["progress.tar".into()]).is_err());
    }

    #[test]
    fn runtime_members_are_hashed_one_by_one() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, progress: &[u8]| {
            let root = dir.path().join(name);
            let path = root.join(std::env::consts::ARCH);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("architecture"), b"aarch64").unwrap();
            let gz = flate2::write::GzEncoder::new(
                fs::File::create(path.join("driver-runtime.tar.gz")).unwrap(),
                flate2::Compression::fast(),
            );
            let mut tar = tar::Builder::new(gz);
            for (member, data) in [
                ("pv/aarch64/kernel", &b"k"[..]),
                ("pv/aarch64/progress.tar", progress),
            ] {
                let mut h = tar::Header::new_gnu();
                h.set_size(data.len() as u64);
                h.set_mode(0o444);
                tar.append_data(&mut h, member, data).unwrap();
            }
            tar.into_inner().unwrap().finish().unwrap();
            fs::write(path.join("seedbox"), b"cli").unwrap();
            let mut v = assets(&dir.path().join(format!("{name}-pv")), b"k", b"p");
            v.seedbox = Some(path.join("seedbox"));
            v.asset_dir = Some(root);
            v.identity(&[Tier::J]).unwrap()
        };
        let a = write("a", b"one");
        let b = write("b", b"two");
        assert_eq!(
            gate(&a, &b, &["progress.tar".into()]).unwrap(),
            ["j/runtime/pv/aarch64/progress.tar"]
        );
    }
}
