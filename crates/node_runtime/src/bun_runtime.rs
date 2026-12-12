use anyhow::{Context as _, Result, bail, ensure};
use http_client::Url;
use semver::Version;
use smol::fs;
use std::{
    collections::HashMap,
    env,
    path::{Path, PathBuf},
    process::Output,
};

use super::{
    NodeRuntimeTrait, NpmCommand, SystemNode, build_npm_command_args, npm_command_env,
    proxy_argument, read_package_installed_version, runtime_adapter::prepare_node_adapter,
};

const MIN_BUN_VERSION: Version = Version::new(1, 3, 0);
const NPM_PACKAGE: &str = "npm@10.9.4";

#[derive(Clone, Debug)]
pub(super) struct BunRuntime {
    bun: PathBuf,
    pub(super) node: std::sync::Arc<Path>,
    scratch_dir: PathBuf,
}

impl BunRuntime {
    pub(super) async fn detect() -> Result<Self> {
        let bun =
            fs::canonicalize(which::which("bun").context("Bun was not found on PATH")?).await?;
        let output = util::command::new_command(&bun)
            .arg("--version")
            .output()
            .await
            .with_context(|| format!("checking Bun version at {}", bun.display()))?;
        ensure!(
            output.status.success(),
            "Bun --version failed at {}:\nstdout: {}\nstderr: {}",
            bun.display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let version = Version::parse(std::str::from_utf8(&output.stdout)?.trim())
            .with_context(|| format!("invalid version from Bun at {}", bun.display()))?;
        ensure!(
            version >= MIN_BUN_VERSION,
            "Bun {MIN_BUN_VERSION} or newer is required for npm package execution; found {version}"
        );
        // Child processes invoking `node` must use the same runtime as their parent.
        let (node, scratch_dir) = prepare_node_adapter(&bun, "bun", &version).await?;
        let output = util::command::new_command(&node)
            .args([
                "-p",
                "JSON.stringify({bun: process.versions.bun, node: process.versions.node})",
            ])
            .output()
            .await
            .context("checking Bun Node.js adapter")?;
        ensure!(
            output.status.success(),
            "Bun Node.js adapter failed at {}:\nstdout: {}\nstderr: {}",
            node.display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        validate_adapter_versions(&output.stdout, &version)?;
        Ok(Self {
            bun,
            node: node.into(),
            scratch_dir,
        })
    }
}

fn validate_adapter_versions(output: &[u8], expected: &Version) -> Result<()> {
    #[derive(serde::Deserialize)]
    struct Versions {
        bun: Version,
        node: Version,
    }
    let versions: Versions = serde_json::from_slice(output)
        .context("Bun does not support the Node.js executable adapter")?;
    ensure!(versions.bun == *expected, "Bun executable adapter is stale");
    ensure!(
        versions.node >= SystemNode::MIN_VERSION,
        "Bun must support Node.js {} or newer; found {}",
        SystemNode::MIN_VERSION,
        versions.node
    );
    Ok(())
}

fn configure_bun_download_environment(
    environment: &mut HashMap<String, String>,
    proxy: Option<&Url>,
) {
    if let Some(proxy) = proxy_argument(proxy) {
        environment.insert("HTTP_PROXY".into(), proxy.clone());
        environment.insert("HTTPS_PROXY".into(), proxy);
    }
}

fn bun_npm_environment(node: &Path, proxy: Option<&Url>) -> HashMap<String, String> {
    let mut environment = npm_command_env(node);
    configure_bun_download_environment(&mut environment, proxy);
    for name in ["BUN_INSTALL_CACHE_DIR", "NO_PROXY"] {
        if let Ok(value) = env::var(name) {
            environment.insert(name.into(), value);
        }
    }
    environment
}

#[async_trait::async_trait]
impl NodeRuntimeTrait for BunRuntime {
    fn boxed_clone(&self) -> Box<dyn NodeRuntimeTrait> {
        Box::new(self.clone())
    }

    fn binary_path(&self) -> Result<PathBuf> {
        Ok(self.node.to_path_buf())
    }

    async fn run_npm_subcommand(
        &self,
        directory: Option<&Path>,
        proxy: Option<&Url>,
        subcommand: &str,
        args: &[&str],
    ) -> Result<Output> {
        let npm = self.npm_command(directory, proxy, subcommand, args).await?;
        let mut command = util::command::new_command(npm.path);
        command.args(npm.args).envs(npm.env);
        if let Some(directory) = directory {
            command.current_dir(directory);
        }
        let output = command.output().await?;
        if !output.status.success() {
            bail!(
                "failed to execute npm {subcommand} through Bun:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(output)
    }

    async fn npm_command(
        &self,
        prefix_dir: Option<&Path>,
        proxy: Option<&Url>,
        subcommand: &str,
        args: &[&str],
    ) -> Result<NpmCommand> {
        // Preserve npm's flags and output contract; Bun only bootstraps and runs the npm CLI.
        let directory = crate::npm_command_directory(prefix_dir, &self.scratch_dir).await?;
        let mut command_args = ["x", "--bun", "--package", NPM_PACKAGE, "npm"]
            .map(String::from)
            .to_vec();
        command_args.extend(build_npm_command_args(
            None,
            Some(&directory),
            &self.scratch_dir.join("npm-cache"),
            None,
            None,
            proxy,
            subcommand,
            args,
        ));
        Ok(NpmCommand {
            current_dir: directory,
            path: self.bun.clone(),
            args: command_args,
            env: bun_npm_environment(&self.node, proxy),
        })
    }

    async fn npm_package_installed_version(
        &self,
        local_package_directory: &Path,
        name: &str,
    ) -> Result<Option<Version>> {
        read_package_installed_version(local_package_directory.join("node_modules"), name).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NODE_CA_CERTS_ENV_VAR, NodeAdapters};

    #[test]
    fn direct_launch_preserves_shell_path_and_selects_adapter_for_children() -> Result<()> {
        smol::block_on(async {
            let adapters = NodeAdapters::default();
            let directory = PathBuf::from("adapter");
            let node = directory.join(if cfg!(windows) { "node.exe" } else { "node" });
            let original = env::join_paths(["old-node", "shell-tools"])?
                .into_string()
                .map_err(|_| anyhow::anyhow!("invalid test PATH"))?;
            let mut environment = HashMap::from([
                ("PATH".to_string(), original.clone()),
                ("CUSTOM".to_string(), "preserved".to_string()),
            ]);
            adapters
                .configure_server_env(Path::new("other-runtime/node"), &mut environment)
                .await?;
            assert_eq!(environment["PATH"], original);
            adapters
                .configure_server_env(Path::new("other-server"), &mut environment)
                .await?;
            assert_eq!(environment["PATH"], original);
            adapters
                .configure_server_env(&node, &mut environment)
                .await?;
            assert_eq!(environment["PATH"], original);
            let selected = std::sync::Arc::<Path>::from(node.clone());
            adapters.register(&selected).await;
            adapters
                .configure_server_env(&node, &mut environment)
                .await?;
            adapters
                .configure_server_env(&node, &mut environment)
                .await?;
            assert_eq!(
                env::split_paths(&environment["PATH"]).collect::<Vec<_>>(),
                [
                    directory.clone(),
                    PathBuf::from("old-node"),
                    PathBuf::from("shell-tools")
                ]
            );
            assert_eq!(environment["CUSTOM"], "preserved");
            environment.insert("PATH".into(), String::new());
            adapters
                .configure_server_env(&node, &mut environment)
                .await?;
            assert_eq!(
                env::split_paths(&environment["PATH"]).next(),
                Some(directory.clone())
            );
            #[cfg(windows)]
            {
                environment.remove("PATH");
                environment.insert("Path".into(), original);
                adapters
                    .configure_server_env(&node, &mut environment)
                    .await?;
                assert!(!environment.contains_key("PATH"));
                assert_eq!(
                    env::split_paths(&environment["Path"]).next(),
                    Some(directory.clone())
                );
                environment.insert("PATH".into(), "extension-tools".into());
                environment.insert("pAtH".into(), "stale-tools".into());
                let (first_key, first_path) = environment
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .context("test PATH is missing")?;
                let expected = std::iter::once(directory.clone())
                    .chain(
                        env::split_paths(&first_path).filter(|entry| entry != directory.as_path()),
                    )
                    .collect::<Vec<_>>();
                adapters
                    .configure_server_env(&node, &mut environment)
                    .await?;
                assert_eq!(
                    environment
                        .keys()
                        .filter(|key| key.eq_ignore_ascii_case("PATH"))
                        .count(),
                    1
                );
                assert_eq!(
                    env::split_paths(&environment[&first_key]).collect::<Vec<_>>(),
                    expected
                );
            }
            drop(selected);
            let mut unrelated = HashMap::new();
            adapters.configure_server_env(&node, &mut unrelated).await?;
            assert!(unrelated.is_empty());
            Ok(())
        })
    }

    #[test]
    fn adapter_requires_bun_and_supported_node_versions() -> Result<()> {
        let version = Version::new(1, 4, 3);
        validate_adapter_versions(br#"{"bun":"1.4.3","node":"26.3.0"}"#, &version)?;
        assert!(validate_adapter_versions(br#"{"node":"26.3.0"}"#, &version).is_err());
        assert!(
            validate_adapter_versions(br#"{"bun":"1.4.3","node":"20.0.0"}"#, &version).is_err()
        );
        assert!(
            validate_adapter_versions(br#"{"bun":"1.4.2","node":"26.3.0"}"#, &version).is_err()
        );
        Ok(())
    }

    #[test]
    fn npm_bootstrap_preserves_ca_and_path() -> Result<()> {
        let mut environment = HashMap::from([
            (
                NODE_CA_CERTS_ENV_VAR.to_string(),
                "corporate-ca.pem".to_string(),
            ),
            ("PATH".to_string(), "adapter".to_string()),
        ]);
        let proxy = Url::parse("http://localhost:8080")?;
        configure_bun_download_environment(&mut environment, Some(&proxy));
        assert_eq!(
            environment.get(NODE_CA_CERTS_ENV_VAR).map(String::as_str),
            Some("corporate-ca.pem")
        );
        assert_eq!(environment.get("PATH").map(String::as_str), Some("adapter"));
        assert_eq!(
            environment.get("HTTP_PROXY").map(String::as_str),
            Some("http://127.0.0.1:8080/")
        );
        assert_eq!(
            environment.get("HTTP_PROXY"),
            environment.get("HTTPS_PROXY")
        );
        Ok(())
    }

    #[test]
    fn npm_arguments_keep_bun_options_before_npm_options() -> Result<()> {
        smol::block_on(async {
            let runtime = BunRuntime {
                bun: PathBuf::from("bun"),
                node: PathBuf::from("adapter/node").into(),
                scratch_dir: PathBuf::from("runtime"),
            };
            let proxy = Url::parse("http://localhost:8080")?;
            let command = runtime
                .npm_command(
                    Some(Path::new("prefix")),
                    Some(&proxy),
                    "exec",
                    &["--", "tool"],
                )
                .await?;
            assert_eq!(command.path, runtime.bun);
            let path = command.env.get("PATH").context("npm PATH is missing")?;
            assert_eq!(
                env::split_paths(path).next().as_deref(),
                runtime.node.parent()
            );
            assert_eq!(
                command.args,
                vec![
                    "x".to_string(),
                    "--bun".to_string(),
                    "--package".to_string(),
                    NPM_PACKAGE.to_string(),
                    "npm".to_string(),
                    "--prefix".to_string(),
                    "prefix".to_string(),
                    "exec".to_string(),
                    format!(
                        "--cache={}",
                        runtime.scratch_dir.join("npm-cache").display()
                    ),
                    "--proxy".to_string(),
                    "http://127.0.0.1:8080/".to_string(),
                    "--".to_string(),
                    "tool".to_string(),
                ]
            );
            assert_eq!(
                command.env.get("HTTPS_PROXY").map(String::as_str),
                Some("http://127.0.0.1:8080/")
            );
            Ok(())
        })
    }
}
