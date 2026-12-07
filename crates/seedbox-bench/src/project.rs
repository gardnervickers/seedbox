//! The J adapter: a fresh `seedbox run` of a pinned project through the CLI,
//! one server per variant started with that variant's SEEDBOX_ASSET_DIR, so
//! no long-lived server can serve another variant's runtime (DESIGN §11).
use crate::{
    bench::Bench,
    measure::{elapsed_ns, Measure},
    variant::Variant,
};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};

pub struct Project {
    seedbox: PathBuf,
    state: PathBuf,
    projects: PathBuf,
    seed: u64,
}

impl Project {
    pub fn new(variant: &Variant, projects: &Path, state: &Path) -> Result<Self, String> {
        let seedbox = variant.require(&variant.seedbox, "seedbox")?.to_owned();
        let asset_dir = variant.require(&variant.asset_dir, "asset-dir")?.to_owned();
        std::fs::create_dir_all(state).map_err(|e| e.to_string())?;
        // The server requires a private state directory.
        std::fs::set_permissions(state, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .map_err(|e| e.to_string())?;
        let project = Self {
            seedbox,
            state: state.to_owned(),
            projects: projects.to_owned(),
            seed: 1,
        };
        // A server left from an earlier session may hold another runtime.
        let _ = project.cli(&["server", "stop"]);
        let mut start = project.command(&["server", "start"]);
        start.env("SEEDBOX_ASSET_DIR", &asset_dir);
        let out = seedbox_exec::output(&mut start).map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(format!(
                "server start: {}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        Ok(project)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(&self.seedbox);
        c.arg("--state").arg(&self.state).args(args);
        c
    }
    fn cli(&self, args: &[&str]) -> Result<std::process::Output, String> {
        seedbox_exec::output(&mut self.command(args)).map_err(|e| e.to_string())
    }

    pub fn launch(&mut self, bench: &Bench) -> Result<(Measure, Vec<u8>), String> {
        let dir = self.projects.join(bench.program);
        let dir = dir.to_str().ok_or("project path is not UTF-8")?;
        let seed = self.seed.to_string();
        let begin = Instant::now();
        let out = self.cli(&["run", dir, "--backend", "pv", "--seed", &seed, "--json"])?;
        let whole_ns = elapsed_ns(begin);
        let doc: Value = serde_json::from_slice(&out.stdout).map_err(|e| {
            format!(
                "{}: {e}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            )
        })?;
        let sim = doc
            .get("simulations")
            .and_then(|s| s.get(0))
            .unwrap_or(&doc);
        let status = &sim["status"];
        let id = sim["metadata"]["id"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if !id.is_empty() {
            // Each launch is a fresh run; keep the state small.
            let _ = self.cli(&["delete", &id]);
        }
        let verdict = status["verdict"].as_str().unwrap_or("none").to_owned();
        if !out.status.success() || verdict != "passed" {
            return Err(format!("{}: verdict {verdict}", out.status));
        }
        let mut m = Measure {
            value_ns: whole_ns,
            whole_ns,
            sim_ns: status["simulatedTimeNs"].as_u64(),
            check: verdict,
            ..Default::default()
        };
        if let Some(stages) = status["stageTimings"].as_object() {
            for (stage, timing) in stages {
                if let Some(ns) = timing["elapsedWallNs"].as_u64() {
                    m.stages.insert(stage.clone(), ns);
                }
            }
        }
        m.resolved.insert(
            "epoch".into(),
            sim["spec"]["clock"]["epochSeconds"].to_string(),
        );
        let mut digests = vec![];
        collect_digests(&sim["spec"], &mut digests);
        digests.sort();
        digests.dedup();
        m.resolved.insert("images".into(), digests.join(" "));
        Ok((m, out.stderr))
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = self.cli(&["server", "stop"]);
    }
}

/// Every `digest` string in the resolved spec: the images the run used.
fn collect_digests(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(map) => {
            for (k, v) in map {
                match v {
                    Value::String(s) if k == "digest" => out.push(s.clone()),
                    _ => collect_digests(v, out),
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|i| collect_digests(i, out)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn digests_are_found_at_any_depth() {
        let spec = serde_json::json!({"oracle": {"image": {"tag": "x", "digest": "sha256:a"}},
            "machines": [{"image": {"digest": "sha256:b"}}]});
        let mut out = vec![];
        super::collect_digests(&spec, &mut out);
        out.sort();
        assert_eq!(out, ["sha256:a", "sha256:b"]);
    }
}
