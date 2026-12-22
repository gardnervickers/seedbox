use super::{boot, PVMachine, Retention};
use seedbox_machine::application::{
    boot_translated, BootSegments, GuestBootstrap, GuestEnvironment, Kernel, Translator,
};
use seedbox_machine::definition::{BackendPolicy, MachineDefinition};
use std::{
    io,
    path::{Path, PathBuf},
};
/// Owns prepared guest inputs for constructing stopped PV machines.
/// Loading performs no build, environment lookup or guest execution. The host
/// worker remains a separately supplied executable. Each created machine uses
/// automatic application instrumentation and owns its derived boot inputs.
pub struct Factory {
    worker: PathBuf,
    bootstrap: GuestBootstrap,
    translator: Translator,
    formatter: Option<Vec<u8>>,
    scratch_root: Option<PathBuf>,
    policy: Option<BackendPolicy>,
    retention: Option<Retention>,
    progress_budget: seedbox_spec::progress::ProgressBudget,
}
/// The translator `progress.tar` names in its one entry: the marker of the
/// kernel's own AMD64 compiler, or the retained ARM64 compiler image.
pub(super) fn translator(bytes: &[u8], machine: u16) -> io::Result<Translator> {
    let mut tar = tar::Archive::new(bytes);
    let mut entries = tar.entries()?;
    let mut entry = entries
        .next()
        .ok_or_else(|| io::Error::other("PV runtime names no translator"))??;
    let file = entry.header().entry_type().is_file();
    let kind = entry.path()?.into_owned();
    let translator = if kind == Path::new("arm64-compiler") {
        if machine != 183
            || !file
            || !seedbox_machine::application::ARM64_COMPILER_SIZE.contains(&entry.size())
        {
            return Err(io::Error::other("invalid ARM64 compiler"));
        }
        let mut image = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut image)?;
        Translator::Arm64(image)
    } else if kind == Path::new("amd64-kernel") {
        if machine != 62 || !file || entry.size() != 0 {
            return Err(io::Error::other("invalid AMD64 translator marker"));
        }
        Translator::Amd64
    } else {
        return Err(io::Error::other(format!(
            "unknown PV translator runtime entry {}",
            kind.display()
        )));
    };
    if entries.next().is_some() {
        return Err(io::Error::other("unexpected PV translator runtime entry"));
    }
    Ok(translator)
}
impl Factory {
    /// Load and validate the explicit offline-built guest asset directory once.
    /// Required files and supported structural formats are checked during load;
    /// runtime incompatibility can still fail when run. No alternate location is tried.
    /// An optional `mke2fs` is validated as static guest ELF and retained when
    /// present; configured named volumes require it, ordinary creation does not.
    ///
    /// `epoch_seconds` is the realtime epoch of every machine this factory
    /// creates: on every boot, before Ready, the guest sets `CLOCK_REALTIME` to
    /// the epoch plus the machine counter (its time base) plus the boot's
    /// realtime offset, which derives from its boot seed. Use one epoch for
    /// all machines of a run, including spawned machines; it is part of each
    /// machine's boot inputs and snapshots, not a Driver setting.
    pub fn new(worker: &Path, guest_assets: &Path, epoch_seconds: u32) -> io::Result<Self> {
        use seedbox_machine::machine::assets;
        assets::executable(worker)?;
        let kernel = assets::read(guest_assets, "kernel")?;
        guest::kernel(&kernel)?;
        let init = assets::read(guest_assets, "init")?;
        assets::elf(&init, guest::ELF_MACHINE, true)?;
        let command_line = assets::arguments(guest_assets, 2048)?;
        let bytes = assets::read(guest_assets, "progress.tar")?;
        let translator = translator(&bytes, guest::ELF_MACHINE)?;
        let path = guest_assets.join("mke2fs");
        let formatter = match std::fs::read(&path) {
            Ok(bytes) => {
                assets::elf(&bytes, guest::ELF_MACHINE, true)
                    .map_err(|e| io::Error::other(format!("{}: {e}", path.display())))?;
                Some(bytes)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("{}: {error}", path.display()),
                ));
            }
        };
        Ok(Self {
            worker: worker.to_owned(),
            bootstrap: GuestBootstrap {
                kernel: Kernel {
                    image: kernel,
                    command_line,
                },
                init,
                base_initramfs: vec![],
                epoch_seconds,
            },
            translator,
            formatter,
            scratch_root: None,
            policy: None,
            retention: None,
            progress_budget: seedbox_spec::progress::ProgressBudget::MACHINE_DEFAULT,
        })
    }
    /// Select exact named backend semantics for subsequently created machines.
    /// Without it, machines carry no named policy; an explicit default selects
    /// named policy with controller sockets disabled. Validation occurs before
    /// construction. This never configures or reseeds a restored machine.
    // Policy lives on the factory so ordinary, configured and verbatim creation
    // all apply it without a definition field.
    pub fn with_policy(mut self, policy: BackendPolicy) -> io::Result<Self> {
        policy.validate().map_err(io::Error::other)?;
        self.policy = Some(policy);
        Ok(self)
    }
    /// Derive a translated application without changing the supplied workload.
    /// Construction consumes no clock or RNG and executes no guest instructions.
    /// Unsupported resources or unpackageable launch inputs are errors.
    pub fn create(&mut self, definition: &MachineDefinition) -> io::Result<PVMachine> {
        self.create_selected(definition, None)
    }
    /// Set the accepted PV instrumentation progress budget for subsequently
    /// created machines. Default is 32. The explicit nonzero value is encoded
    /// in each launch record and retained by its closed boot snapshot;
    /// this performs no guest work and changes no already-created machine.
    // The service resolves one PV budget into its factory inventory; a
    // definition field would churn unrelated Driver codecs.
    pub fn with_progress_budget(
        mut self,
        budget: impl Into<seedbox_spec::progress::ProgressBudget>,
    ) -> Self {
        self.progress_budget = budget.into();
        self
    }
    /// Place subsequently created machines' private host files under `root`.
    /// This applies to both create and create_configured. The path is owned,
    /// but the caller owns the existing directory and must keep it available
    /// until its machines, and the snapshots they retain, are dropped. No filesystem work occurs in this
    /// builder; creation reports an invalid or unavailable root as an error.
    /// The effective absolute root must be UTF-8 (including relative-path
    /// resolution); unsupported encoding is refused before private files exist.
    /// Without this builder, standalone temporary-file behavior is unchanged.
    /// The root is host authority, not a guest input or snapshot field; restore
    /// must supply new authority with [`PVMachine::from_snapshot_in`].
    pub fn with_scratch_root(mut self, root: &Path) -> Self {
        self.scratch_root = Some(root.to_owned());
        self
    }
    /// Have subsequently created machines keep the snapshots of their live
    /// boots in their workers ([`Retention`]). Like the scratch root this is
    /// host authority, not a snapshot field: a restored machine is told with
    /// [`PVMachine::retain_snapshots`].
    pub fn with_retained_snapshots(mut self, retention: Retention) -> Self {
        self.retention = Some(retention);
        self
    }
    /// Construct with explicit per-guest setup, retaining it in the boot bytes.
    /// Named volumes require definition.disk and the optional static mke2fs
    /// guest asset loaded by new; missing prerequisites fail before guest work.
    /// Ordinary create remains unconfigured, including generic control behavior.
    // The guest environment is a per-call factory input, not definition metadata.
    pub fn create_configured(
        &mut self,
        definition: &MachineDefinition,
        environment: &GuestEnvironment,
    ) -> io::Result<PVMachine> {
        self.create_selected(definition, Some(environment))
    }
    /// Assemble the segments of the configured Linux boot archive that creation
    /// uses (their concatenation), including the factory's translator and
    /// selected progress budget. This consumes no clock/RNG, starts no process
    /// and creates no private files.
    /// Named-volume prerequisites are checked; native RAM constraints are not.
    /// The returned bytes can therefore be sized before choosing guest RAM.
    // Preparation sizes the exact bytes creation uses; an estimate could not
    // account for retained configuration and instrumentation.
    pub fn boot_archive_configured(
        &self,
        definition: &MachineDefinition,
        environment: &GuestEnvironment,
    ) -> io::Result<BootSegments> {
        environment
            .check_attachments(definition.disk.is_some(), self.formatter.is_some())
            .map_err(io::Error::other)?;
        self.assemble(definition, Some(environment))
    }
    /// The boot segments, once attachments are checked.
    fn assemble(
        &self,
        definition: &MachineDefinition,
        environment: Option<&GuestEnvironment>,
    ) -> io::Result<BootSegments> {
        boot_translated(
            &definition.application,
            &self.bootstrap,
            environment,
            self.formatter.as_deref(),
            self.progress_budget.get(),
            &self.translator,
        )
        .map_err(io::Error::other)
    }
    fn create_selected(
        &mut self,
        definition: &MachineDefinition,
        environment: Option<&GuestEnvironment>,
    ) -> io::Result<PVMachine> {
        if let Some(environment) = environment {
            environment
                .check_attachments(definition.disk.is_some(), self.formatter.is_some())
                .map_err(io::Error::other)?;
        }
        boot::RamLayout::native(definition.resources.memory_bytes).map_err(io::Error::other)?;
        let initrd = self.assemble(definition, environment)?.concat();
        self.construct_archive(definition, initrd)
    }
    /// Construct with an already complete Linux boot archive, used verbatim.
    /// The caller supplies the guest init, epoch/setup recipe and mandatory PV
    /// instrumentation in these bytes. No filesystem packaging or additional
    /// instrumentation occurs. RAM, disk and network still come from the
    /// definition; kernel and command line come from this factory. Workload
    /// filesystem/launch fields are not repackaged by this entry. Native RAM
    /// checks and scratch placement have the same semantics as ordinary creation.
    // Retained complete boot archives are authoritative inputs, not application
    // archives to overlay or instrument a second time.
    pub fn create_boot_archive(
        &mut self,
        definition: &MachineDefinition,
        archive: Vec<u8>,
    ) -> io::Result<PVMachine> {
        boot::RamLayout::native(definition.resources.memory_bytes).map_err(io::Error::other)?;
        self.construct_archive(definition, archive)
    }
    /// Construct like [`Self::create_boot_archive`] from a complete boot
    /// archive that is these files one after another (its segments, or one
    /// whole archive), each of its length, which the caller retains unchanged
    /// while the machine or any snapshot of it exists. Each boot's worker maps
    /// the files in place; nothing else reads them until a whole capture.
    pub fn create_boot_archive_files(
        &mut self,
        definition: &MachineDefinition,
        files: Vec<(PathBuf, u64)>,
    ) -> io::Result<PVMachine> {
        boot::RamLayout::native(definition.resources.memory_bytes).map_err(io::Error::other)?;
        self.construct_archive(definition, super::Initrd::Files(files.into()))
    }
    fn construct_archive(
        &self,
        definition: &MachineDefinition,
        initrd: impl Into<super::Initrd>,
    ) -> io::Result<PVMachine> {
        let (command_line, network) = super::command_line(
            &self.bootstrap.kernel.command_line,
            definition.network.as_ref(),
        );
        let mut machine = match self.scratch_root.as_deref() {
            Some(root) => PVMachine::construct_with_memory_in(
                &self.worker,
                self.bootstrap.kernel.image.clone(),
                initrd,
                command_line,
                definition.disk.clone(),
                network,
                definition.resources.memory_bytes,
                Some(root),
            ),
            None => PVMachine::construct_with_memory(
                &self.worker,
                self.bootstrap.kernel.image.clone(),
                initrd,
                command_line,
                definition.disk.clone(),
                network,
                definition.resources.memory_bytes,
            ),
        }
        .map_err(io::Error::other)?;
        // All three public creation routes meet here, exactly once, before a
        // worker exists. Restore bypasses this factory and validates saved policy.
        if let Some(policy) = &self.policy {
            machine.configure_policy(&definition.name, policy)?;
        }
        if let Some(retention) = self.retention {
            machine.retain_snapshots(retention);
        }
        Ok(machine)
    }
}
/// Guest architecture details of the private kernel.
#[cfg(target_arch = "aarch64")]
mod guest {
    pub(super) const ELF_MACHINE: u16 = 183;
    pub(super) fn kernel(bytes: &[u8]) -> std::io::Result<()> {
        seedbox_machine::machine::assets::kernel(bytes)
    }
}
#[cfg(target_arch = "x86_64")]
mod guest {
    pub(super) const ELF_MACHINE: u16 = 62;
    /// A bzImage for the 64-bit boot protocol; the worker checks its layout.
    pub(super) fn kernel(bytes: &[u8]) -> std::io::Result<()> {
        if bytes.get(0x202..0x206) != Some(b"HdrS".as_slice()) {
            return Err(std::io::Error::other(
                "invalid or incompatible guest Linux bzImage",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
