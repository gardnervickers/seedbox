//! The C adapter: the fixture under real `drrun` and the progress client in a
//! Colima container on one CPU. The guest runtime (progress.tar) is unpacked
//! once per digest and mounted at /seedbox, where its loader paths point.
use crate::{
    bench::Bench,
    measure::{elapsed_ns, Measure},
    variant::Variant,
};
use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};

pub struct Colima {
    runtime: PathBuf,
    image: String,
    budget: u32,
    options: Vec<String>,
    fixtures: PathBuf,
    pub cpu: String,
    /// Run the fixture without drrun (the `native` command's baseline).
    pub native: bool,
}

impl Colima {
    pub fn new(
        variant: &Variant,
        extra: &[String],
        fixtures: &Path,
        cache: &Path,
    ) -> Result<Self, String> {
        let tar = variant.progress()?;
        let digest =
            crate::variant::sha256_file(&tar).map_err(|e| format!("{}: {e}", tar.display()))?;
        let runtime = cache.join(format!("runtime-{}", &digest[..16]));
        if !runtime.join("seedbox/progress/bin64/drrun").exists() {
            let partial = cache.join(format!(".runtime-{}-{}", &digest[..16], std::process::id()));
            std::fs::create_dir_all(&partial).map_err(|e| e.to_string())?;
            let file = std::fs::File::open(&tar).map_err(|e| e.to_string())?;
            tar::Archive::new(file)
                .unpack(&partial)
                .map_err(|e| format!("{}: {e}", tar.display()))?;
            std::fs::rename(&partial, &runtime).map_err(|e| e.to_string())?;
        }
        let mut options = variant.translator_options.clone();
        options.extend(extra.iter().cloned());
        Ok(Self {
            runtime,
            image: variant.image.clone(),
            budget: variant.budget,
            options,
            fixtures: fixtures.to_owned(),
            cpu: "1".into(),
            native: false,
        })
    }

    fn command(&self, bench: &Bench) -> Command {
        let mut c = Command::new("docker");
        c.args([
            "run",
            "--rm",
            "--cpuset-cpus",
            &self.cpu,
            "--memory=2g",
            "--pids-limit=1024",
        ])
        .args(["--security-opt", "seccomp=unconfined", "--network=none"])
        .arg("-v")
        .arg(format!(
            "{}:/seedbox:ro",
            self.runtime.join("seedbox").display()
        ))
        .arg("-v")
        .arg(format!("{}:/bench:ro", self.fixtures.display()));
        for (k, v) in bench.env {
            c.arg("-e").arg(format!("{k}={v}"));
        }
        if self.native {
            let program = format!("/bench/{}", bench.program);
            c.args(["--entrypoint", &program, &self.image])
                .args(bench.args);
            return c;
        }
        c.args(["--entrypoint", "/seedbox/progress/bin64/drrun", &self.image])
            .args(["-opt_speed", "-disable_traces"])
            .args([
                "-ldstex2cas",
                "-no_hw_cache_consistency",
                "-fake_ctr_dic",
                "-shared_ignorable_syscall_bbs",
            ])
            .args(&self.options)
            .args(["-c", "/seedbox/progress/libseedbox_progress.so"])
            .args(["--blocks-per-progress-call", &self.budget.to_string(), "--"])
            .arg(format!("/bench/{}", bench.program))
            .args(bench.args);
        c
    }

    pub fn launch(&mut self, bench: &Bench) -> Result<(Measure, Vec<u8>), String> {
        let begin = Instant::now();
        let out =
            seedbox_exec::output(&mut self.command(bench)).map_err(|e| format!("docker: {e}"))?;
        let whole_ns = elapsed_ns(begin);
        let stdout = String::from_utf8_lossy(&out.stdout);
        if !out.status.success() {
            let tail = &out.stderr[out.stderr.len().saturating_sub(400)..];
            return Err(format!("{}: {}", out.status, String::from_utf8_lossy(tail)));
        }
        let (fixture, check) = crate::bench::parse_work_line(&stdout)
            .ok_or_else(|| format!("no work line in output: {}", stdout.trim()))?;
        Ok((
            Measure {
                value_ns: fixture,
                whole_ns,
                fixture_ns: Some(fixture),
                check,
                ..Default::default()
            },
            out.stderr,
        ))
    }
}
