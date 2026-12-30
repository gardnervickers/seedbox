//! Image preparation through the Docker-compatible API. The engine owns builds,
//! caching and layer application; Seedbox retains the exported filesystem.
use crate::{
    config::{ImageSource, Service},
    execution::CancellationToken,
    guest::Architecture,
    oci::{ImageTransport, ImportedImage, RootFilesystem},
    store::{ContentDigest, ContentStore},
    Error, Result,
};
use bollard::{
    models::BuildInfoAux,
    query_parameters::{
        BuildImageOptionsBuilder, CreateImageOptionsBuilder, ExportImageOptions,
        InspectImageOptions,
    },
    Docker,
};
use futures_util::{Stream, StreamExt};
use std::{collections::BTreeMap, fs, path::Path, time::Duration};
use tokio::io::AsyncWriteExt;

pub struct ContainerTransport {
    pub docker: Docker,
    pub cancellation: CancellationToken,
    pub progress: fn(&str),
    /// Engine digest that keys reuse of an image's exported filesystem. An
    /// image ID names fixed content, so the same engine merging the same
    /// image yields the same bytes. `None` exports every time.
    pub export_cache: Option<ContentDigest>,
}
/// Keys cached image exports. Change it whenever export or layer merging
/// changes the bytes produced for the same image.
const EXPORT_FORMAT: &str = "image-export-v2";
fn setup(error: impl std::fmt::Display) -> Error {
    Error::Setup(format!("container image preparation: {error}"))
}
fn immutable_reference(info: bollard::models::ImageInspect) -> Result<String> {
    // Docker's containerd store may return a platform manifest ID that cannot
    // be looked up on its own. A repository digest is an immutable lookup key.
    info.repo_digests
        .unwrap_or_default()
        .into_iter()
        .next()
        .or(info.id)
        .ok_or_else(|| setup("image has no immutable reference"))
}
/// What an engine build's event stream has said so far.
#[derive(Default)]
struct BuildProgress {
    id: Option<String>,
    step_error: Option<String>,
}
impl BuildProgress {
    fn observe(&mut self, event: bollard::models::BuildInfo, progress: fn(&str)) -> Result<()> {
        if let Some(error) = event.error_detail {
            return Err(setup(
                error.message.unwrap_or_else(|| "image build failed".into()),
            ));
        }
        match event.aux {
            Some(BuildInfoAux::Default(aux)) => self.id = aux.id,
            Some(BuildInfoAux::BuildKit(status)) => {
                for vertex in status.vertexes {
                    if !vertex.name.is_empty() {
                        progress(&format!(
                            "{}{}",
                            if vertex.cached { "cached: " } else { "" },
                            vertex.name
                        ));
                    }
                    // A step's error is progress, not the build's result:
                    // BuildKit shares a step among concurrent identical builds
                    // and reports it cancelled to all but the one that runs it.
                    // A failed build ends with error_detail.
                    if !vertex.error.is_empty() {
                        progress(&format!("{}: {}", vertex.name, vertex.error));
                        self.step_error = Some(vertex.error);
                    }
                }
                for log in status.logs {
                    for line in String::from_utf8_lossy(&log.msg).lines() {
                        progress(line);
                    }
                }
            }
            None => (),
        }
        if let Some(stream) = event.stream {
            for line in stream.lines().filter(|line| !line.is_empty()) {
                progress(line);
            }
        }
        Ok(())
    }
    /// The built image's ID, once the stream has ended.
    fn image(self) -> Result<String> {
        self.id.ok_or_else(|| {
            setup(
                self.step_error
                    .unwrap_or_else(|| "engine build completed without an image ID".into()),
            )
        })
    }
}
/// The value of the image API's `platform` query.
fn platform_query(architecture: Architecture) -> String {
    serde_json::json!({"os": "linux", "architecture": architecture.oci_name()}).to_string()
}
/// A pulled or built image.
struct Resolved {
    /// The client, at the API version the engine speaks.
    docker: Docker,
    /// Immutable reference.
    image: String,
    /// The platform to ask for, if the engine takes one.
    platform: Option<String>,
}
impl ContainerTransport {
    fn check(&self) -> Result<()> {
        if self.cancellation.is_cancelled() {
            Err(Error::PreparationCancelled)
        } else {
            Ok(())
        }
    }
    async fn next<S: Stream + Unpin>(&self, stream: &mut S) -> Result<Option<S::Item>> {
        loop {
            self.check()?;
            tokio::select! {
                item = stream.next() => return Ok(item),
                _ = tokio::time::sleep(Duration::from_millis(50)) => (),
            }
        }
    }
    /// Pull or build the service's image.
    async fn resolve(
        &self,
        service: &Service,
        directory: &Path,
        architecture: Architecture,
    ) -> Result<Resolved> {
        self.check()?;
        let docker = self.docker.clone().negotiate_version().await.map_err(|error| Error::Setup(format!(
            "cannot connect to a Docker-compatible engine: {error}; start Docker or Podman, or set DOCKER_HOST to its API socket")))?;
        let version = docker.version().await.map_err(setup)?;
        let podman = version
            .components
            .unwrap_or_default()
            .iter()
            .any(|component| component.name == "Podman Engine");
        // Select the requested platform explicitly for Docker's multi-platform
        // image stores.
        let platform = (!podman).then(|| platform_query(architecture));
        let inspect = || {
            platform.clone().map(|platform| InspectImageOptions {
                platform: Some(platform),
                ..Default::default()
            })
        };
        let image = match &service.source {
            ImageSource::Registry { reference } => {
                match docker.inspect_image(reference, inspect()).await {
                    Ok(info)
                        if info.os.as_deref() == Some("linux")
                            && info.architecture.as_deref() == Some(architecture.oci_name()) =>
                    {
                        (self.progress)(&format!("using local image {reference}"));
                        immutable_reference(info)?
                    }
                    // Docker's containerd store can return an incomplete inspect
                    // record for a platform that has not been pulled yet.
                    Ok(_)
                    | Err(bollard::errors::Error::JsonDataError { .. })
                    | Err(bollard::errors::Error::DockerResponseServerError {
                        status_code: 404,
                        ..
                    }) => {
                        (self.progress)(&format!(
                            "pulling {reference} for {}",
                            architecture.platform()
                        ));
                        let mut pull = docker.create_image(
                            Some(
                                CreateImageOptionsBuilder::default()
                                    .from_image(reference)
                                    .platform(architecture.platform())
                                    .build(),
                            ),
                            None,
                            None,
                        );
                        while let Some(event) = self.next(&mut pull).await? {
                            let event = event.map_err(setup)?;
                            if let Some(error) = event.error_detail {
                                return Err(setup(
                                    error.message.unwrap_or_else(|| "image pull failed".into()),
                                ));
                            }
                            if let Some(status) = event.status {
                                (self.progress)(&status);
                            }
                        }
                        immutable_reference(
                            docker
                                .inspect_image(reference, inspect())
                                .await
                                .map_err(setup)?,
                        )?
                    }
                    Err(error) => return Err(setup(error)),
                }
            }
            ImageSource::Build {
                context,
                dockerfile,
            } => {
                (self.progress)(&format!(
                    "building {} (engine cache enabled)",
                    dockerfile.display()
                ));
                let tar = directory.join("context.tar");
                crate::build_context::archive(context, dockerfile, &tar, &|| self.check())?;
                let relative = dockerfile
                    .strip_prefix(context)
                    .map_err(|_| setup("Dockerfile must be inside its build context"))?;
                let file = tokio::fs::File::open(&tar).await?;
                let mut options = BuildImageOptionsBuilder::default()
                    .dockerfile(&relative.to_string_lossy())
                    .platform(architecture.platform())
                    .rm(true)
                    .forcerm(true)
                    .nocache(false);
                let session = tempfile::Builder::new()
                    .prefix("seedbox-build-")
                    .tempdir()?;
                if !podman {
                    options = options
                        .version(bollard::query_parameters::BuilderVersion::BuilderBuildKit)
                        .session(
                            &session
                                .path()
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy(),
                        );
                }
                let options = options.build();
                let mut build = docker.build_image(
                    options,
                    None,
                    Some(bollard::body_try_stream(tokio_util::io::ReaderStream::new(
                        file,
                    ))),
                );
                let mut outcome = BuildProgress::default();
                while let Some(event) = self.next(&mut build).await? {
                    outcome.observe(event.map_err(setup)?, self.progress)?;
                }
                outcome.image()?
            }
        };
        self.check()?;
        let info = docker
            .inspect_image(&image, inspect())
            .await
            .map_err(setup)?;
        if info.os.as_deref() != Some("linux")
            || info.architecture.as_deref() != Some(architecture.oci_name())
        {
            return Err(setup(format!("image must be {}", architecture.platform())));
        }
        Ok(Resolved {
            docker,
            image,
            platform,
        })
    }
    async fn export(&self, resolved: &Resolved, directory: &Path) -> Result<serde_json::Value> {
        self.check()?;
        (self.progress)("exporting image layers");
        let options = resolved
            .platform
            .clone()
            .map(|platform| ExportImageOptions {
                platform: Some(vec![platform]),
            });
        let mut stream = resolved.docker.export_image(&resolved.image, options);
        let archive = directory.join("image.tar");
        let mut file = tokio::fs::File::create(&archive).await?;
        let mut size = 0u64;
        while let Some(bytes) = self.next(&mut stream).await? {
            let bytes = bytes.map_err(setup)?;
            size = size
                .checked_add(bytes.len() as u64)
                .filter(|n| *n <= 4 << 30)
                .ok_or_else(|| setup("exported image exceeds 4 GiB"))?;
            file.write_all(&bytes).await?;
        }
        file.flush().await?;
        drop(file);
        (self.progress)("merging image layers");
        crate::image_archive::merge(
            &archive,
            &directory.join("layers"),
            &directory.join("filesystem.tar"),
            &self.cancellation,
        )
    }
}
impl ImageTransport for ContainerTransport {
    fn import(
        &self,
        service: &Service,
        directory: &Path,
        store: &ContentStore,
        context: Option<(&crate::preparation::PreparationContext, &str)>,
        architecture: Architecture,
    ) -> Result<ImportedImage> {
        self.check()?;
        if let Some((context, _)) = context {
            context.check()?;
        }
        fs::create_dir_all(directory)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(setup)?;
        let resolved = runtime.block_on(self.resolve(service, directory, architecture))?;
        let record = self
            .export_cache
            .as_ref()
            .map(|engine| export_record(engine, architecture, &resolved.image));
        let (config_bytes, layer, view) = match record
            .as_ref()
            .and_then(|record| cached_export(store, record))
        {
            Some((config_bytes, layer, view)) => {
                (self.progress)("reusing exported image layers");
                (config_bytes, layer, Some(view))
            }
            None => {
                let mut config = runtime.block_on(self.export(&resolved, directory))?;
                let layer = store.put_file(&directory.join("filesystem.tar"))?;
                // This is an OCI-shaped snapshot of the engine's resolved filesystem,
                // not a claim to be the registry's original layered manifest.
                config["rootfs"] = serde_json::json!({"type":"layers", "diff_ids":[format!("sha256:{}", layer.hex())]});
                (serde_json::to_vec(&config)?, layer, None)
            }
        };
        // Only the manifest is written here: the import verifies the stored
        // config and layer instead of copies of them.
        let raw = directory.join("metadata");
        fs::create_dir(&raw)?;
        let config_digest = store.put(&config_bytes)?;
        fs::write(
            raw.join("manifest.json"),
            serde_json::to_vec(&serde_json::json!({
                "schemaVersion":2,
                "config":{"mediaType":"application/vnd.oci.image.config.v1+json", "digest":format!("sha256:{}",config_digest.hex()), "size":config_bytes.len()},
                "layers":[{"mediaType":"application/vnd.oci.image.layer.v1.tar", "digest":format!("sha256:{}",layer.hex()), "size":store.size(&layer)?}]
            }))?,
        )?;
        let image = crate::oci::import_metadata_for_arch(&raw, service, store, architecture)?;
        let view = match view {
            Some(view) => view,
            None => {
                // Machines boot this logical view of the export. It derives from
                // the layer and this build alone, so it is recorded with them,
                // only once the image has imported and with the export record last.
                let archive = directory.join("rootfs.tar");
                prefix_archive(&directory.join("filesystem.tar"), &archive, &|| {
                    self.check()
                })?;
                let view = store.put(&crate::driver_preparation::logical_archive(&archive)?)?;
                if let Some(record) = &record {
                    store.set_record(&view_record(record, &layer), &view)?;
                    store.set_record(record, &config_digest)?;
                }
                view
            }
        };
        Ok(ImportedImage {
            image,
            rootfs: RootFilesystem::Stored(view),
            auxiliary: BTreeMap::new(),
            provenance: BTreeMap::new(),
        })
    }
}

/// Names one image's export by this build (the engine digest) and platform.
fn export_record(engine: &ContentDigest, architecture: Architecture, image: &str) -> ContentDigest {
    ContentDigest::of(
        serde_json::json!([EXPORT_FORMAT, engine, architecture.platform(), image])
            .to_string()
            .as_bytes(),
    )
}

/// Names the filesystem view this build derived from one recorded export's
/// layer. The export record already names this build, so a rebuilt Seedbox
/// renders its own view instead of reusing an older one.
fn view_record(export: &ContentDigest, layer: &ContentDigest) -> ContentDigest {
    ContentDigest::of(
        serde_json::json!(["filesystem-view", export, layer])
            .to_string()
            .as_bytes(),
    )
}

/// The config bytes, filesystem object and filesystem view a recorded export
/// points at, when all are still in the store. Anything else is a miss and
/// exports again.
fn cached_export(
    store: &ContentStore,
    record: &ContentDigest,
) -> Option<(Vec<u8>, ContentDigest, ContentDigest)> {
    let config = store.read(&store.record(record)?).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&config).ok()?;
    let [layer] = value["rootfs"]["diff_ids"].as_array()?.as_slice() else {
        return None;
    };
    let layer =
        ContentDigest::try_from(layer.as_str()?.strip_prefix("sha256:")?.to_owned()).ok()?;
    store.size(&layer).ok()?;
    let view = store.record(&view_record(record, &layer))?;
    store.size(&view).ok()?;
    Some((config, layer, view))
}

/// Prefix metadata only. Guest filesystem paths are never extracted on the host.
fn prefix_archive(input: &Path, output: &Path, check: &dyn Fn() -> Result<()>) -> Result<()> {
    fn relative(path: &Path) -> Result<std::path::PathBuf> {
        let mut result = std::path::PathBuf::new();
        for component in path.components() {
            match component {
                std::path::Component::Normal(part) => result.push(part),
                std::path::Component::CurDir => (),
                _ => return Err(setup("unsafe path in exported filesystem")),
            }
        }
        Ok(result)
    }
    let mut root = tar::Header::new_gnu();
    root.set_entry_type(tar::EntryType::Directory);
    root.set_mode(0o755);
    root.set_uid(0);
    root.set_gid(0);
    root.set_mtime(0);
    root.set_size(0);
    let mut scan = tar::Archive::new(std::io::BufReader::new(fs::File::open(input)?));
    let mut found_root = false;
    for entry in scan.entries_with_seek()? {
        check()?;
        let mut entry = entry?;
        if relative(&entry.path()?)?.as_os_str().is_empty() {
            if found_root || !entry.header().entry_type().is_dir() {
                return Err(setup("invalid or duplicate export root"));
            }
            root = export_header(&mut entry, Path::new("."))?;
            found_root = true;
        }
    }
    let mut result = tar::Builder::new(std::io::BufWriter::new(fs::File::create(output)?));
    result.append_data(&mut root, "rootfs", std::io::empty())?;
    let mut input = tar::Archive::new(std::io::BufReader::new(fs::File::open(input)?));
    for entry in input.entries()? {
        check()?;
        let mut entry = entry?;
        let path = relative(&entry.path()?)?;
        if path.as_os_str().is_empty() {
            continue;
        }
        let mut header = export_header(&mut entry, &path)?;
        let name = Path::new("rootfs").join(path);
        if let Some(link) = entry.link_name()?.map(|path| path.into_owned()) {
            let target = if header.entry_type().is_hard_link() {
                Path::new("rootfs").join(relative(&link)?)
            } else {
                link
            };
            result.append_link(&mut header, name, target)?;
        } else {
            result.append_data(&mut header, name, &mut entry)?;
        }
    }
    std::io::Write::flush(&mut result.into_inner()?)?;
    Ok(())
}

/// An overlayfs xattr that only records the build host's layer storage.
fn overlay_bookkeeping(field: &str) -> bool {
    [
        "SCHILY.xattr.user.overlay.",
        "SCHILY.xattr.trusted.overlay.",
    ]
    .iter()
    .filter_map(|prefix| field.strip_prefix(prefix))
    .any(|name| matches!(name, "origin" | "impure" | "nlink" | "uuid"))
}

pub(crate) fn export_header<R: std::io::Read>(
    entry: &mut tar::Entry<'_, R>,
    path: &Path,
) -> Result<tar::Header> {
    let mut header = entry.header().clone();
    // Callers give the entry a new path and link target. The tar crate writes
    // the USTAR prefix only when it splits a path longer than 100 bytes, so a
    // source prefix would be read back in front of a new path that fits in
    // `name` (`rootfs/DIR` + `DIR/NAME`). Clear every source path field.
    if let Some(ustar) = header.as_ustar_mut() {
        ustar.prefix.fill(0);
    }
    let fields = header.as_old_mut();
    fields.name.fill(0);
    fields.linkname.fill(0);
    header.set_size(entry.size());
    if let Some(extensions) = entry.pax_extensions()? {
        for extension in extensions {
            let extension = extension?;
            let field = extension.key().map_err(setup)?;
            match field {
                "uid" | "gid" | "mtime" => {
                    let value = extension.value().map_err(setup)?;
                    // Newc stores whole seconds. Fractional timestamps have
                    // the same truncation as the existing filesystem writer.
                    let value = if field == "mtime" {
                        if let Some((whole, fraction)) = value.split_once('.') {
                            if !fraction.bytes().all(|b| b.is_ascii_digit()) {
                                return Err(setup("invalid export timestamp"));
                            }
                            whole
                        } else {
                            value
                        }
                    } else {
                        value
                    };
                    let value = value.parse::<u32>().map_err(setup)? as u64;
                    match field {
                        "uid" => header.set_uid(value),
                        "gid" => header.set_gid(value),
                        _ => header.set_mtime(value),
                    }
                }
                "path" | "linkpath" | "size" | "atime" | "ctime" | "uname" | "gname" => (),
                // Rootless engines export the bookkeeping overlay storage keeps for
                // itself. These describe the build host's layer storage, not the
                // image. Overlay xattrs that change layer contents (opaque,
                // whiteout, redirect, metacopy) are still refused below.
                _ if overlay_bookkeeping(field) => {}
                _ => {
                    return Err(setup(format!(
                        "exported filesystem {}: unsupported extended metadata {field}",
                        path.display()
                    )))
                }
            }
        }
    }
    Ok(header)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bollard::{
        moby::buildkit::v1::{StatusResponse, Vertex},
        models::{BuildInfo, ErrorDetail, ImageId},
    };
    use std::io::{BufRead, Read, Write};
    fn step(name: &str, error: &str) -> BuildInfo {
        BuildInfo {
            aux: Some(BuildInfoAux::BuildKit(StatusResponse {
                vertexes: vec![Vertex {
                    name: name.into(),
                    error: error.into(),
                    ..Default::default()
                }],
                ..Default::default()
            })),
            ..Default::default()
        }
    }
    fn built(id: &str) -> BuildInfo {
        BuildInfo {
            aux: Some(BuildInfoAux::Default(ImageId {
                id: Some(id.into()),
            })),
            ..Default::default()
        }
    }
    #[test]
    fn a_cancelled_shared_step_does_not_fail_a_build_that_completes() {
        let mut outcome = BuildProgress::default();
        for event in [
            step(
                "[2/2] COPY bin/blob /blob",
                "context canceled: context canceled",
            ),
            step("[2/2] COPY bin/blob /blob", ""),
            built("sha256:built"),
        ] {
            outcome.observe(event, |_| ()).unwrap();
        }
        assert_eq!(outcome.image().unwrap(), "sha256:built");
    }
    #[test]
    fn a_build_without_an_image_reports_its_step_error() {
        let mut outcome = BuildProgress::default();
        outcome
            .observe(step("[2/2] RUN exit 7", "process did not complete"), |_| ())
            .unwrap();
        let error = outcome.image().unwrap_err().to_string();
        assert!(error.contains("process did not complete"), "{error}");
    }
    #[test]
    fn an_error_detail_fails_the_build() {
        let event = BuildInfo {
            error_detail: Some(ErrorDetail {
                message: Some("RUN exit 7: exit code 7".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let error = BuildProgress::default()
            .observe(event, |_| ())
            .unwrap_err()
            .to_string();
        assert!(error.contains("exit code 7"), "{error}");
    }
    #[test]
    fn overlay_bookkeeping_xattrs_are_ignored_and_content_xattrs_refused() {
        let export = |key: &str| {
            let mut tar = tar::Builder::new(Vec::new());
            tar.append_pax_extensions([(key, &b"y"[..])]).unwrap();
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o755);
            header.set_size(0);
            tar.append_data(&mut header, "bin/app", std::io::empty())
                .unwrap();
            let bytes = tar.into_inner().unwrap();
            let mut archive = tar::Archive::new(bytes.as_slice());
            let mut entry = archive.entries().unwrap().next().unwrap().unwrap();
            export_header(&mut entry, Path::new("bin/app")).map(|_| ())
        };
        // Opaque directories, whiteouts, redirects and metacopy change what a
        // layer contains; dropping them would silently resurrect files.
        for key in [
            "SCHILY.xattr.trusted.overlay.opaque",
            "SCHILY.xattr.user.overlay.opaque",
            "SCHILY.xattr.trusted.overlay.whiteout",
            "SCHILY.xattr.user.overlay.redirect",
            "SCHILY.xattr.trusted.overlay.metacopy",
            "SCHILY.xattr.trusted.overlay.origin2",
        ] {
            let error = export(key).unwrap_err().to_string();
            assert!(error.contains(key), "{key}: {error}");
        }
        for key in [
            "SCHILY.xattr.user.overlay.origin",
            "SCHILY.xattr.trusted.overlay.origin",
            "SCHILY.xattr.trusted.overlay.impure",
            "SCHILY.xattr.user.overlay.nlink",
            "SCHILY.xattr.trusted.overlay.uuid",
        ] {
            assert!(export(key).is_ok(), "{key}");
        }
    }
    #[test]
    fn unsupported_xattr_names_the_image_path_and_key() {
        let mut tar = tar::Builder::new(Vec::new());
        tar.append_pax_extensions([("SCHILY.xattr.security.capability", &b"value"[..])])
            .unwrap();
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o755);
        header.set_size(0);
        tar.append_data(&mut header, "bin/app", std::io::empty())
            .unwrap();
        let bytes = tar.into_inner().unwrap();
        let mut archive = tar::Archive::new(bytes.as_slice());
        let mut entry = archive.entries().unwrap().next().unwrap().unwrap();
        let error = export_header(&mut entry, Path::new("bin/app"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("bin/app"), "{error}");
        assert!(
            error.contains("SCHILY.xattr.security.capability"),
            "{error}"
        );
    }

    #[test]
    fn image_export_is_read_only_and_cancellable() {
        for cancel in [false, true] {
            let token = CancellationToken::default();
            let server_token = token.clone();
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let mut tar = tar::Builder::new(Vec::new());
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o755);
            header.set_uid(123);
            header.set_gid(456);
            header.set_mtime(0);
            header.set_size(3);
            tar.append_data(&mut header, "app", &b"app"[..]).unwrap();
            let layer = tar.into_inner().unwrap();
            let config = br#"{"os":"linux","architecture":"amd64","config":{"Cmd":["/app"]}}"#;
            let manifest = br#"[{"Config":"config.json","Layers":["layer.tar"]}]"#;
            let mut image = tar::Builder::new(Vec::new());
            for (name, bytes) in [
                ("manifest.json", &manifest[..]),
                ("config.json", &config[..]),
                ("layer.tar", &layer[..]),
            ] {
                let mut header = tar::Header::new_gnu();
                header.set_mode(0o644);
                header.set_size(bytes.len() as u64);
                image.append_data(&mut header, name, bytes).unwrap();
            }
            let filesystem = image.into_inner().unwrap();
            let server = std::thread::spawn(move || {
                let mut requests = Vec::new();
                loop {
                    let (mut connection, _) = listener.accept().unwrap();
                    let guard = seedbox_test_time::HangGuard::new(
                        "image-export fixture receives an actual HTTP request",
                        Duration::from_secs(30),
                    );
                    connection
                        .set_read_timeout(Some(guard.remaining().unwrap()))
                        .unwrap();
                    let mut reader = std::io::BufReader::new(connection.try_clone().unwrap());
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let request = line.trim().to_owned();
                    let mut length = 0;
                    loop {
                        line.clear();
                        reader.read_line(&mut line).unwrap();
                        if line == "\r\n" {
                            break;
                        }
                        if let Some(value) =
                            line.to_ascii_lowercase().strip_prefix("content-length:")
                        {
                            length = value.trim().parse().unwrap();
                        }
                    }
                    reader.read_exact(&mut vec![0; length]).unwrap();
                    let body = if request.contains("/version ") {
                        br#"{"ApiVersion":"1.44","Version":"test"}"#.to_vec()
                    } else if request.contains("/get?") {
                        if cancel {
                            server_token.cancel();
                        }
                        filesystem.clone()
                    } else {
                        assert!(
                            request.contains("/images/") && request.contains("/json?"),
                            "{request}"
                        );
                        br#"{"Id":"sha256:test","Os":"linux","Architecture":"amd64"}"#.to_vec()
                    };
                    let done = request.contains("/get?");
                    requests.push(request);
                    let status = "200 OK";
                    let _ = write!(
                        connection,
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = connection.write_all(&body);
                    if done {
                        return requests;
                    }
                }
            });
            let directory = tempfile::tempdir().unwrap();
            let simulation = crate::config::parse(
                "name: fixture\nmachines: {}\noracle: {image: example/app}\n",
                &directory.path().join("seedbox.yaml"),
                &BTreeMap::new(),
            )
            .unwrap();
            let transport = ContainerTransport {
                docker: Docker::connect_with_http(
                    &format!("http://{address}"),
                    10,
                    bollard::API_DEFAULT_VERSION,
                )
                .unwrap(),
                cancellation: token,
                progress: |_| {},
                export_cache: None,
            };
            let store = ContentStore::new(directory.path().join("store"));
            let result = transport.import(
                &simulation.services["oracle"],
                &directory.path().join("image"),
                &store,
                None,
                Architecture::Amd64,
            );
            if cancel {
                assert!(matches!(result, Err(Error::PreparationCancelled)));
            } else {
                let imported = result.unwrap();
                assert_eq!(imported.image.launch.argv, ["/app"]);
                let RootFilesystem::Stored(view) = imported.rootfs else {
                    panic!("expected a stored view")
                };
                let view = store.read(&view).unwrap();
                let mut archive = tar::Archive::new(view.as_slice());
                let entry = archive.entries().unwrap().nth(1).unwrap().unwrap();
                assert_eq!(entry.path().unwrap().as_ref(), Path::new("app"));
                assert_eq!(
                    (entry.header().uid().unwrap(), entry.header().gid().unwrap()),
                    (123, 456)
                );
            }
            let requests = server.join().unwrap();
            assert!(requests.iter().all(|request| request.starts_with("GET ")));
        }
    }

    /// Docker ends every progress message with CRLF, and may send a message and
    /// its CRLF in separate chunks.
    #[test]
    fn a_line_ending_in_its_own_chunk_ends_the_progress_stream() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut pulled = false;
            loop {
                let (mut connection, _) = listener.accept().unwrap();
                let mut reader = std::io::BufReader::new(connection.try_clone().unwrap());
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                    line.clear();
                }
                let (status, chunks): (_, &[&str]) = if request.contains("/version ") {
                    ("200 OK", &[r#"{"ApiVersion":"1.44","Version":"test"}"#])
                } else if request.contains("/images/create?") {
                    pulled = true;
                    ("200 OK", &[r#"{"status":"pulled"}"#, "\r\n"])
                } else if pulled {
                    (
                        "200 OK",
                        &[r#"{"Id":"sha256:test","Os":"linux","Architecture":"amd64"}"#],
                    )
                } else {
                    ("404 Not Found", &[r#"{"message":"No such image"}"#])
                };
                write!(connection, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
                for chunk in chunks {
                    write!(connection, "{:x}\r\n{chunk}\r\n", chunk.len()).unwrap();
                }
                write!(connection, "0\r\n\r\n").unwrap();
                // The second inspection after the pull is the last request.
                if pulled && request.contains("/json?") && request.contains("sha256") {
                    return;
                }
            }
        });
        let directory = tempfile::tempdir().unwrap();
        let simulation = crate::config::parse(
            "name: fixture\nmachines: {}\noracle: {image: example/app}\n",
            &directory.path().join("seedbox.yaml"),
            &BTreeMap::new(),
        )
        .unwrap();
        let transport = ContainerTransport {
            docker: Docker::connect_with_http(
                &format!("http://{address}"),
                10,
                bollard::API_DEFAULT_VERSION,
            )
            .unwrap(),
            cancellation: CancellationToken::default(),
            progress: |_| {},
            export_cache: None,
        };
        let resolved = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(transport.resolve(
                &simulation.services["oracle"],
                directory.path(),
                Architecture::Amd64,
            ))
            .unwrap();
        assert_eq!(resolved.image, "sha256:test");
        server.join().unwrap();
    }

    #[test]
    fn a_recorded_export_is_reused_for_the_same_engine_and_image() {
        let mut tar = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o755);
        header.set_mtime(0);
        header.set_size(3);
        tar.append_data(&mut header, "app", &b"app"[..]).unwrap();
        let layer = tar.into_inner().unwrap();
        let config = br#"{"os":"linux","architecture":"amd64","config":{"Cmd":["/app"]}}"#;
        let manifest = br#"[{"Config":"config.json","Layers":["layer.tar"]}]"#;
        let mut image = tar::Builder::new(Vec::new());
        for (name, bytes) in [
            ("manifest.json", &manifest[..]),
            ("config.json", &config[..]),
            ("layer.tar", &layer[..]),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o644);
            header.set_size(bytes.len() as u64);
            image.append_data(&mut header, name, bytes).unwrap();
        }
        let export = image.into_inner().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let exports = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let served = exports.clone();
        std::thread::spawn(move || {
            for connection in listener.incoming() {
                let mut connection = connection.unwrap();
                let mut reader = std::io::BufReader::new(connection.try_clone().unwrap());
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                    line.clear();
                }
                let body = if request.contains("/version ") {
                    br#"{"ApiVersion":"1.44","Version":"test"}"#.to_vec()
                } else if request.contains("/get?") {
                    served.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    export.clone()
                } else {
                    br#"{"Id":"sha256:test","Os":"linux","Architecture":"amd64"}"#.to_vec()
                };
                let _ = write!(
                    connection,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = connection.write_all(&body);
            }
        });
        let directory = tempfile::tempdir().unwrap();
        let simulation = crate::config::parse(
            "name: fixture\nmachines: {}\noracle: {image: example/app}\n",
            &directory.path().join("seedbox.yaml"),
            &BTreeMap::new(),
        )
        .unwrap();
        let store = ContentStore::new(directory.path().join("store"));
        let import_as = |service: &Service, engine: &[u8], name: &str| {
            let transport = ContainerTransport {
                docker: Docker::connect_with_http(
                    &format!("http://{address}"),
                    10,
                    bollard::API_DEFAULT_VERSION,
                )
                .unwrap(),
                cancellation: CancellationToken::default(),
                progress: |_| {},
                export_cache: Some(ContentDigest::of(engine)),
            };
            transport.import(
                service,
                &directory.path().join(name),
                &store,
                None,
                Architecture::Amd64,
            )
        };
        let import = |engine: &[u8], name: &str| {
            let imported = import_as(&simulation.services["oracle"], engine, name).unwrap();
            let RootFilesystem::Stored(view) = &imported.rootfs else {
                panic!("expected a stored view")
            };
            (imported.image, store.read(view).unwrap())
        };
        let exported = import(b"engine", "first");
        assert_eq!(exports.load(std::sync::atomic::Ordering::SeqCst), 1);
        let reused = import(b"engine", "second");
        assert_eq!(exports.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(reused, exported);
        // Another engine exports again rather than trusting this one's merge.
        assert_eq!(import(b"other engine", "third"), exported);
        assert_eq!(exports.load(std::sync::atomic::Ordering::SeqCst), 2);
        // Nor does a view recorded for another engine's export of the same
        // layer stand in for this engine's own.
        let layer = &exported.0.layers[0];
        let other = export_record(
            &ContentDigest::of(b"other engine"),
            Architecture::Amd64,
            "sha256:test",
        );
        let planted = store.put(b"another build's view").unwrap();
        store
            .set_record(&view_record(&other, layer), &planted)
            .unwrap();
        assert_eq!(import(b"engine", "planted"), exported);
        assert_eq!(exports.load(std::sync::atomic::Ordering::SeqCst), 2);
        // A record whose objects are gone is a miss, not an error.
        fs::remove_dir_all(directory.path().join("store/sha256")).unwrap();
        assert_eq!(import(b"engine", "fourth"), exported);
        assert_eq!(exports.load(std::sync::atomic::Ordering::SeqCst), 3);
        // So is one whose filesystem view alone is gone, or whose layer alone is.
        let view = ContentDigest::of(&exported.1);
        fs::remove_file(directory.path().join("store/sha256").join(view.hex())).unwrap();
        assert_eq!(import(b"engine", "fifth"), exported);
        assert_eq!(exports.load(std::sync::atomic::Ordering::SeqCst), 4);
        fs::remove_file(directory.path().join("store/sha256").join(layer.hex())).unwrap();
        assert_eq!(import(b"engine", "sixth"), exported);
        assert_eq!(exports.load(std::sync::atomic::Ordering::SeqCst), 5);
        // An export that a service can't launch records nothing, so the next
        // import exports again.
        let unlaunchable = crate::config::parse(
            "name: fixture\nmachines: {}\noracle: {image: example/app, entrypoint: [\"\"]}\n",
            &directory.path().join("seedbox.yaml"),
            &BTreeMap::new(),
        )
        .unwrap();
        let Err(error) = import_as(&unlaunchable.services["oracle"], b"new engine", "rejected")
        else {
            panic!("a service without an executable imported")
        };
        assert!(error.to_string().contains("no executable"), "{error}");
        assert_eq!(exports.load(std::sync::atomic::Ordering::SeqCst), 6);
        assert_eq!(import(b"new engine", "seventh"), exported);
        assert_eq!(exports.load(std::sync::atomic::Ordering::SeqCst), 7);
    }

    /// A path of exactly `length` bytes ending in a 30-byte name of `leaf`,
    /// in components short enough for a USTAR split wherever one fits.
    fn path_of(length: usize, leaf: char) -> String {
        let directory: String = (0..length - 31)
            .map(|i| {
                if i % 20 == 19 && i + 1 < length - 31 {
                    '/'
                } else {
                    'a'
                }
            })
            .collect();
        format!("{directory}/{}", leaf.to_string().repeat(30))
    }

    #[derive(Debug, PartialEq)]
    struct Entry {
        path: std::path::PathBuf,
        kind: tar::EntryType,
        link: Option<std::path::PathBuf>,
        data: Vec<u8>,
    }

    fn entries(archive: &Path) -> Vec<Entry> {
        let mut archive = tar::Archive::new(fs::File::open(archive).unwrap());
        archive
            .entries()
            .unwrap()
            .map(|entry| {
                let mut entry = entry.unwrap();
                let mut data = vec![];
                entry.read_to_end(&mut data).unwrap();
                Entry {
                    path: entry.path().unwrap().components().collect(),
                    kind: entry.header().entry_type(),
                    link: entry.link_name().unwrap().map(|link| link.into_owned()),
                    data,
                }
            })
            .collect()
    }

    /// How an engine might encode paths too long for the 100-byte `name`.
    #[derive(Clone, Copy, Debug)]
    enum Encoding {
        /// USTAR prefix/name split, falling back to GNU long names.
        Ustar,
        /// GNU long name and long link records.
        Gnu,
        /// PAX `path`/`linkpath` records over truncated header fields.
        Pax,
    }

    fn append(
        tar: &mut tar::Builder<fs::File>,
        encoding: Encoding,
        kind: tar::EntryType,
        path: &str,
        link: Option<&str>,
        data: &[u8],
    ) {
        let mut header = match encoding {
            Encoding::Gnu => tar::Header::new_gnu(),
            Encoding::Ustar | Encoding::Pax => tar::Header::new_ustar(),
        };
        header.set_entry_type(kind);
        header.set_mode(if kind.is_dir() { 0o755 } else { 0o644 });
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_size(data.len() as u64);
        if let Encoding::Pax = encoding {
            let mut records = vec![];
            if path.len() > 100 {
                records.push(("path", path.as_bytes()));
            }
            if let Some(link) = link.filter(|link| link.len() > 100) {
                records.push(("linkpath", link.as_bytes()));
            }
            if !records.is_empty() {
                tar.append_pax_extensions(records).unwrap();
            }
            let raw = header.as_mut_bytes();
            let path = &path.as_bytes()[..path.len().min(100)];
            raw[..path.len()].copy_from_slice(path);
            if let Some(link) = link {
                let link = &link.as_bytes()[..link.len().min(100)];
                raw[157..157 + link.len()].copy_from_slice(link);
            }
            header.set_cksum();
            tar.append(&header, data).unwrap();
        } else if let Some(link) = link {
            tar.append_link(&mut header, path, link).unwrap();
        } else {
            tar.append_data(&mut header, path, data).unwrap();
        }
    }

    #[test]
    fn rerooting_keeps_every_path_and_link_target_through_the_transport_archive() {
        let mut lengths: Vec<usize> = (90..=110).chain(254..=258).collect();
        lengths.push(300);
        for encoding in [Encoding::Ustar, Encoding::Gnu, Encoding::Pax] {
            let directory = tempfile::tempdir().unwrap();
            let export = directory.path().join("export.tar");
            let mut tar = tar::Builder::new(fs::File::create(&export).unwrap());
            let mut expected = vec![Entry {
                path: ".".into(),
                kind: tar::EntryType::Directory,
                link: None,
                data: vec![],
            }];
            let mut paths: Vec<_> = lengths
                .iter()
                .map(|length| (path_of(*length, 'f'), path_of(*length, 'd')))
                .collect();
            // One component longer than a header field cannot be split.
            paths.push((format!("usr/{}", "f".repeat(120)), "d".repeat(120)));
            for (file, dir) in paths {
                let symlink = format!("{file}-symlink");
                let hardlink = format!("{file}-hardlink");
                let target = format!("/{file}");
                append(
                    &mut tar,
                    encoding,
                    tar::EntryType::Directory,
                    &format!("{dir}/"),
                    None,
                    b"",
                );
                append(
                    &mut tar,
                    encoding,
                    tar::EntryType::Regular,
                    &file,
                    None,
                    file.as_bytes(),
                );
                append(
                    &mut tar,
                    encoding,
                    tar::EntryType::Symlink,
                    &symlink,
                    Some(&target),
                    b"",
                );
                append(
                    &mut tar,
                    encoding,
                    tar::EntryType::Link,
                    &hardlink,
                    Some(&file),
                    b"",
                );
                expected.extend(
                    [
                        (dir, tar::EntryType::Directory, None, vec![]),
                        (
                            file.clone(),
                            tar::EntryType::Regular,
                            None,
                            file.clone().into_bytes(),
                        ),
                        (symlink, tar::EntryType::Symlink, Some(target), vec![]),
                        (hardlink, tar::EntryType::Link, Some(file), vec![]),
                    ]
                    .map(|(path, kind, link, data)| Entry {
                        path: path.into(),
                        kind,
                        link: link.map(Into::into),
                        data,
                    }),
                );
            }
            tar.finish().unwrap();
            drop(tar);

            let transport = directory.path().join("rootfs.tar");
            prefix_archive(&export, &transport, &|| Ok(())).unwrap();
            let rooted = |path: &Path| Path::new("rootfs").join(path).components().collect();
            let expected_transport: Vec<_> = expected
                .iter()
                .map(|entry| Entry {
                    path: rooted(&entry.path),
                    kind: entry.kind,
                    link: entry.link.as_ref().map(|link| {
                        if entry.kind.is_hard_link() {
                            rooted(link)
                        } else {
                            link.clone()
                        }
                    }),
                    data: entry.data.clone(),
                })
                .collect();
            assert_eq!(entries(&transport), expected_transport, "{encoding:?}");

            let guest = directory.path().join("guest.tar");
            fs::write(
                &guest,
                crate::driver_preparation::logical_archive(&transport).unwrap(),
            )
            .unwrap();
            for (actual, expected) in entries(&guest).iter().zip(&expected) {
                assert_eq!(actual, expected, "{encoding:?}");
            }
            assert_eq!(entries(&guest).len(), expected.len(), "{encoding:?}");
        }
    }
}
