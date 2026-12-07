//! Write ELF cores of the stopped PV guests in a checkpoint, for drgn, crash
//! or gdb with the guest kernel's debug vmlinux (`machinePvKernelDebug`).
//!
//! ```text
//! cargo run --release -p seedbox-machine-pv --example vmcore -- \
//!     CHECKPOINT KERNEL_DIR OUTPUT_DIR [MACHINE...]
//! ```
//!
//! CHECKPOINT is a `seedbox checkpoint` file, or one machine's encoded PV
//! snapshot (a checkpoint body). KERNEL_DIR holds the guest kernel's
//! System.map and kernel.config, as `machinePvKernelDebug` does. Each selected machine (all by default) is
//! written to `OUTPUT_DIR/MACHINE.core`. Nothing is written to the
//! checkpoint. See tools/guest-inspect for the analyzer scripts.

#[cfg(all(seedbox_pv, target_arch = "aarch64"))]
mod export {
    use seedbox_machine::snapshot::DecodeLimits;
    use seedbox_machine_pv::machine::pv::{Kernel, Snapshot};
    use std::{
        fs::File,
        io::{BufReader, BufWriter, Read},
        path::{Path, PathBuf},
    };

    type Error = Box<dyn std::error::Error>;
    const MAGIC: &[u8] = b"SBXPVS01";

    fn limits(length: u64) -> DecodeLimits {
        DecodeLimits {
            encoded_bytes: length,
            allocation_bytes: length.saturating_mul(2).saturating_add(1 << 30),
            collection_items: 1 << 24,
            total_items: 1 << 26,
            string_bytes: 1 << 24,
            blob_bytes: length,
        }
    }

    fn write(name: &str, snapshot: Snapshot, kernel: &Kernel, output: &Path) -> Result<(), Error> {
        let path = output.join(format!("{name}.core"));
        let mut out = BufWriter::new(File::create_new(&path)?);
        let info = snapshot.write_vmcore(kernel, &mut out)?;
        println!(
            "{}: {} {} pc {:#x}, PHYS_OFFSET {:#x}, {} MiB",
            path.display(),
            info.release,
            info.mode,
            info.pc,
            info.phys_offset,
            info.bytes >> 20
        );
        Ok(())
    }

    /// `(name, sha256)` of each machine body a checkpoint manifest names.
    fn machines(manifest: &serde_json::Value) -> Result<Vec<(String, String)>, Error> {
        let start = &manifest["definition"]["start"]["manifest"];
        let names = start["state"]["world"]["machine_names"]
            .as_array()
            .ok_or("checkpoint lacks machine names")?;
        let bodies = start["machines"]
            .as_array()
            .ok_or("checkpoint lacks machine bodies")?;
        names
            .iter()
            .zip(bodies)
            .map(|(name, body)| {
                Ok((
                    name.as_str().ok_or("machine name")?.to_owned(),
                    body["sha256"]
                        .as_str()
                        .ok_or("machine body digest")?
                        .to_owned(),
                ))
            })
            .collect()
    }

    pub fn main() -> Result<(), Error> {
        let arguments: Vec<String> = std::env::args().skip(1).collect();
        let [checkpoint, kernel, output, selected @ ..] = &arguments[..] else {
            return Err("usage: vmcore CHECKPOINT KERNEL_DIR OUTPUT_DIR [MACHINE...]".into());
        };
        let kernel = Path::new(kernel);
        let kernel = Kernel::parse(
            &std::fs::read_to_string(kernel.join("System.map"))?,
            &std::fs::read_to_string(kernel.join("kernel.config"))?,
        )?;
        let output = PathBuf::from(output);
        std::fs::create_dir_all(&output)?;
        let mut file = BufReader::new(File::open(checkpoint)?);
        let length = file.get_ref().metadata()?.len();
        let mut magic = [0; 8];
        file.read_exact(&mut magic)?;
        drop(file);
        if magic == MAGIC {
            let snapshot = Snapshot::read_from(
                &mut BufReader::new(File::open(checkpoint)?),
                &limits(length),
            )?;
            let name = Path::new(checkpoint)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("machine");
            return write(name, snapshot, &kernel, &output);
        }
        // A checkpoint file: simulation.json, then objects/<sha256> in order.
        let mut archive = tar::Archive::new(BufReader::new(File::open(checkpoint)?));
        let mut wanted: Vec<(String, String)> = Vec::new();
        for entry in archive.entries()? {
            let mut entry = entry?;
            let path = entry.path()?.to_string_lossy().into_owned();
            if path == "simulation.json" {
                let mut text = String::new();
                entry.read_to_string(&mut text)?;
                wanted = machines(&serde_json::from_str(&text)?)?
                    .into_iter()
                    .filter(|(name, _)| selected.is_empty() || selected.contains(name))
                    .collect();
                if wanted.is_empty() {
                    return Err("no such machine in the checkpoint".into());
                }
                continue;
            }
            let Some(digest) = path.strip_prefix("objects/") else {
                continue;
            };
            // Machines in identical states share one body.
            let names: Vec<&String> = wanted
                .iter()
                .filter(|(_, sha)| sha == digest)
                .map(|(name, _)| name)
                .collect();
            if names.is_empty() {
                continue;
            }
            let size = entry.size();
            let snapshot = Snapshot::read_from(&mut entry, &limits(size))?;
            for name in names {
                // A machine between boots has no guest to show.
                if let Err(error) = write(name, snapshot.clone(), &kernel, &output) {
                    eprintln!("{name}: {error}");
                }
            }
        }
        Ok(())
    }
}

fn main() {
    #[cfg(all(seedbox_pv, target_arch = "aarch64"))]
    if let Err(error) = export::main() {
        eprintln!("vmcore: {error}");
        std::process::exit(1);
    }
    #[cfg(not(all(seedbox_pv, target_arch = "aarch64")))]
    {
        eprintln!("vmcore: PV guest cores are written on ARM64 hosts");
        std::process::exit(1);
    }
}
