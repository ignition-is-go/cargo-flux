use crate::manifest::{
    BridgeTarget, Ecosystem, PackageId, RawPackage, TaskOptIn, WarnedDependencyRef,
};
use crate::plugins::{BatchedExecution, ExecutionUnit, ManifestPlugin, expand_workspace_members};
use crate::tasks::{BatchScope, ResolvedTask, TaskCommand, TaskRegistry};
use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

mod cache;

pub(crate) struct CargoPlugin;

impl ManifestPlugin for CargoPlugin {
    fn name(&self) -> &'static str {
        "cargo"
    }

    fn prepare_execution(
        &self,
        invocation: &crate::execution::Invocation<'_>,
    ) -> Option<crate::execution::PreparedInvocation> {
        cache::record::prepare(
            invocation.program,
            invocation.args,
            invocation.cwd,
            invocation.variables,
            invocation.capture_stdout,
        )
    }

    fn dispatch_entrypoint(&self) -> Result<()> {
        cache::record::compiler_entry()
    }

    fn snapshot_policy(
        &self,
        options: &toml::Table,
    ) -> Result<Box<dyn crate::snapshot::SnapshotPolicy>> {
        Ok(Box::new(cache::Policy::from_options(options)?))
    }

    fn cache_key(&self, root: &Path, scope: &str, packages: &[String]) -> Result<String> {
        cache::compatibility_key(root, scope, packages)
    }

    fn discover_manifests(&self, root: &Path) -> Result<Vec<PathBuf>> {
        let manifest_path = root.join("Cargo.toml");
        if !manifest_path.exists() {
            return Ok(Vec::new());
        }

        let content = fs::read_to_string(&manifest_path)
            .with_context(|| format!("failed to read manifest {}", manifest_path.display()))?;
        let manifest = toml::from_str::<CargoManifest>(&content).with_context(|| {
            format!("failed to parse cargo manifest {}", manifest_path.display())
        })?;

        let mut manifests = Vec::new();
        if manifest.package.is_some() {
            manifests.push(manifest_path.clone());
        }

        if let Some(workspace) = manifest.workspace {
            manifests.extend(expand_workspace_members(
                root,
                &workspace.members.unwrap_or_default(),
                &workspace.exclude.unwrap_or_default(),
                "Cargo.toml",
            )?);
        }

        manifests.sort();
        manifests.dedup();
        Ok(manifests)
    }

    fn parse_manifest(&self, path: &Path) -> Result<RawPackage> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("failed to read manifest {}", path.display()))?;
        let manifest = toml::from_str::<CargoManifest>(&content)
            .with_context(|| format!("failed to parse cargo manifest {}", path.display()))?;
        let package = match manifest.package {
            Some(package) => package,
            None => {
                let fallback_name = path
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|name| name.to_str())
                    .unwrap_or("workspace");
                CargoPackage {
                    name: fallback_name.to_string(),
                    metadata: None,
                    publish: None,
                }
            }
        };

        // Collect workspace-local dependencies from the top-level tables and every
        // `[target.<cfg>.*]` table, so platform-specific deps still form graph edges.
        let workspace = inherited_workspace(path)?;
        let mut normal_dependencies = Vec::new();
        let mut build_dependencies = Vec::new();
        let mut dev_dependencies = Vec::new();
        let dependency_tables = std::iter::once(&manifest.dependencies)
            .chain(manifest.target.iter().flatten().map(|(_, tables)| tables));
        for tables in dependency_tables {
            normal_dependencies.extend(local_cargo_dependencies(
                tables.dependencies.clone().unwrap_or_default(),
                workspace.as_ref(),
            )?);
            build_dependencies.extend(local_cargo_dependencies(
                tables.build_dependencies.clone().unwrap_or_default(),
                workspace.as_ref(),
            )?);
            dev_dependencies.extend(local_cargo_dependencies(
                tables.dev_dependencies.clone().unwrap_or_default(),
                workspace.as_ref(),
            )?);
        }

        let mut deps = normal_dependencies;
        deps.extend(build_dependencies.iter().cloned());
        deps.sort();
        deps.dedup();
        let mut warned_deps = dev_dependencies
            .into_iter()
            .map(|name| WarnedDependencyRef {
                name,
                section: "dev-dependencies".to_string(),
            })
            .collect::<Vec<_>>();
        warned_deps.extend(
            build_dependencies
                .into_iter()
                .map(|name| WarnedDependencyRef {
                    name,
                    section: "build-dependencies".to_string(),
                }),
        );
        warned_deps.sort_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then(left.section.cmp(&right.section))
        });
        warned_deps
            .dedup_by(|left, right| left.name == right.name && left.section == right.section);
        let (task_opt_ins, bridged_dependencies) =
            if let Some(flux) = package.metadata.and_then(|metadata| metadata.flux) {
                (parse_task_opt_ins(flux.tasks), parse_bridges(flux.bridges)?)
            } else {
                Default::default()
            };

        Ok(RawPackage {
            cargo_publishable: {
                let publish = match &package.publish {
                    Some(value)
                        if value.get("workspace").and_then(toml::Value::as_bool) == Some(true) =>
                    {
                        Some(
                            workspace
                                .as_ref()
                                .and_then(|w| w.get("package"))
                                .and_then(|p| p.get("publish"))
                                .context("inherited workspace.package.publish is missing")?,
                        )
                    }
                    value => value.as_ref(),
                };
                match publish {
                    None => true,
                    Some(toml::Value::Boolean(value)) => *value,
                    Some(toml::Value::Array(registries)) => !registries.is_empty(),
                    Some(_) => anyhow::bail!("unsupported package.publish in {}", path.display()),
                }
            },
            id: PackageId::new(Ecosystem::Cargo, &package.name),
            name: package.name,
            ecosystem: Ecosystem::Cargo,
            manifest_path: path.to_path_buf(),
            js_package_manager: None,
            task_opt_ins,
            bridged_dependencies,
            declared_dependencies: deps,
            warned_declared_dependencies: warned_deps,
        })
    }
}

fn inherited_workspace(path: &Path) -> Result<Option<toml::Value>> {
    for directory in path.parent().context("manifest parent")?.ancestors() {
        let manifest = directory.join("Cargo.toml");
        if !manifest.is_file() {
            continue;
        }
        let value: toml::Value = toml::from_str(&fs::read_to_string(&manifest)?)?;
        if let Some(workspace) = value.get("workspace") {
            return Ok(Some(workspace.clone()));
        }
    }
    Ok(None)
}

fn local_cargo_dependencies(
    dependencies: BTreeMap<String, toml::Value>,
    workspace: Option<&toml::Value>,
) -> Result<Vec<String>> {
    dependencies
        .into_iter()
        .filter(|(_, value)| is_local_cargo_dependency(value))
        .map(|(name, value)| {
            let inherited = if value.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
                Some(
                    workspace
                        .and_then(|w| w.get("dependencies"))
                        .and_then(|d| d.get(&name))
                        .with_context(|| format!("workspace dependency `{name}` is missing"))?,
                )
            } else {
                None
            };
            Ok(value
                .get("package")
                .or_else(|| inherited.and_then(|v| v.get("package")))
                .and_then(toml::Value::as_str)
                .map(str::to_owned)
                .unwrap_or(name))
        })
        .collect()
}

fn is_local_cargo_dependency(value: &toml::Value) -> bool {
    let Some(table) = value.as_table() else {
        return false;
    };

    table.contains_key("path")
        || table
            .get("workspace")
            .and_then(toml::Value::as_bool)
            .unwrap_or(false)
}

#[derive(Debug, Deserialize)]
struct CargoManifest {
    package: Option<CargoPackage>,
    workspace: Option<CargoWorkspace>,
    #[serde(flatten)]
    dependencies: CargoDependencyTables,
    /// Platform-specific dependency tables: `[target.'cfg(...)'.dependencies]` and friends.
    target: Option<BTreeMap<String, CargoDependencyTables>>,
}

#[derive(Debug, Default, Deserialize)]
struct CargoDependencyTables {
    dependencies: Option<BTreeMap<String, toml::Value>>,
    #[serde(rename = "dev-dependencies")]
    dev_dependencies: Option<BTreeMap<String, toml::Value>>,
    #[serde(rename = "build-dependencies")]
    build_dependencies: Option<BTreeMap<String, toml::Value>>,
}

#[derive(Debug, Deserialize)]
struct CargoWorkspace {
    members: Option<Vec<String>>,
    exclude: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct CargoPackage {
    name: String,
    publish: Option<toml::Value>,
    metadata: Option<CargoPackageMetadata>,
}

#[derive(Debug, Deserialize)]
struct CargoPackageMetadata {
    flux: Option<FluxManifestConfig>,
}

#[derive(Debug, Deserialize)]
struct FluxManifestConfig {
    #[serde(default)]
    tasks: TaskOptInsField,
    #[serde(default)]
    bridges: Vec<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(untagged)]
enum TaskOptInsField {
    #[default]
    Empty,
    List(Vec<String>),
    Map(BTreeMap<String, TaskOptInConfig>),
}

#[derive(Debug, Deserialize, Default)]
struct TaskOptInConfig {
    #[serde(default)]
    variables: BTreeMap<String, String>,
}

fn parse_task_opt_ins(tasks: TaskOptInsField) -> BTreeMap<String, TaskOptIn> {
    match tasks {
        TaskOptInsField::Empty => BTreeMap::new(),
        TaskOptInsField::List(names) => names
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|name| (name, TaskOptIn::default()))
            .collect(),
        TaskOptInsField::Map(entries) => entries
            .into_iter()
            .map(|(name, config)| {
                (
                    name,
                    TaskOptIn {
                        variables: config.variables,
                    },
                )
            })
            .collect(),
    }
}

fn parse_bridges(bridges: Vec<String>) -> Result<Vec<BridgeTarget>> {
    bridges
        .into_iter()
        .map(|bridge| BridgeTarget::parse(&bridge))
        .collect()
}

pub(crate) type BatchCompatibilityKey = (String, Vec<String>, BTreeMap<String, String>);

pub(crate) fn task_batch_compatibility_key(
    resolved: &ResolvedTask,
    tasks: &TaskRegistry,
) -> Result<Option<BatchCompatibilityKey>> {
    if resolved.ecosystem != Ecosystem::Cargo || !tasks.workspace_batchable(&resolved.task_name)? {
        return Ok(None);
    }
    Ok(cargo_batch_command(&resolved.command).map(|command| {
        (
            resolved.task_name.clone(),
            command,
            resolved.variables.clone(),
        )
    }))
}

pub(crate) fn batch_execution_units(
    group: Vec<ResolvedTask>,
    tasks: &TaskRegistry,
    root: &Path,
    coverage: &BatchCoverage,
) -> Result<Vec<ExecutionUnit>> {
    let mut units = Vec::new();
    let mut pending_batches =
        BTreeMap::<(String, Vec<String>, BTreeMap<String, String>), Vec<ResolvedTask>>::new();

    for resolved in group {
        if tasks.workspace_batchable(&resolved.task_name)?
            && let Some(command) = cargo_batch_command(&resolved.command)
        {
            pending_batches
                .entry((
                    resolved.task_name.clone(),
                    command,
                    resolved.variables.clone(),
                ))
                .or_default()
                .push(resolved);
        } else {
            units.push(ExecutionUnit::Single(resolved));
        }
    }

    for ((task_name, command, variables), mut resolved_group) in pending_batches {
        resolved_group.sort_by(|left, right| left.package_name.cmp(&right.package_name));
        let scope = tasks.batch_scope(&task_name)?;
        if resolved_group.len() == 1 && scope == BatchScope::Packages {
            units.push(ExecutionUnit::Single(
                resolved_group
                    .into_iter()
                    .next()
                    .expect("single resolved task"),
            ));
            continue;
        }

        let package_names = resolved_group
            .iter()
            .map(|resolved| resolved.package_name.clone())
            .collect::<Vec<_>>();
        let explicitly_opted_in = resolved_group
            .iter()
            .any(|resolved| resolved.explicitly_opted_in);

        units.push(ExecutionUnit::Batch(BatchedExecution {
            task_name: task_name.clone(),
            command: TaskCommand::Argv(batch_command_for_packages(
                command,
                &package_names,
                coverage
                    .get(&task_name)
                    .map_or(&package_names, |covered| covered),
                scope,
            )),
            package_names: package_names.clone(),
            explicitly_opted_in,
            display_label: render_batch_label(&task_name, &package_names, true),
            working_dir: root.to_path_buf(),
            variables,
        }));
    }

    Ok(units)
}

fn cargo_batch_command(command: &TaskCommand) -> Option<Vec<String>> {
    let TaskCommand::Argv(argv) = command else {
        return None;
    };
    let (program, args) = argv.split_first()?;
    (program == "cargo").then(|| {
        let mut command = vec![program.clone()];
        command.extend_from_slice(args);
        command
    })
}

fn batch_command_for_packages(
    mut command: Vec<String>,
    package_names: &[String],
    covered: &[String],
    scope: BatchScope,
) -> Vec<String> {
    let insertion_index = command
        .iter()
        .position(|argument| argument == "--")
        .unwrap_or(command.len());
    let named = match scope {
        BatchScope::Packages => package_names,
        BatchScope::Coverage | BatchScope::Nextest => covered,
    };
    let mut package_arguments: Vec<String> = named
        .iter()
        .flat_map(|package_name| ["-p".to_string(), package_name.clone()])
        .collect();
    if scope == BatchScope::Nextest {
        package_arguments.push("-E".to_string());
        package_arguments.push(
            package_names
                .iter()
                .map(|package_name| format!("package(={package_name})"))
                .collect::<Vec<_>>()
                .join(" | "),
        );
    }
    command.splice(insertion_index..insertion_index, package_arguments);
    command
}

/// Cargo package names each task covers without an affected filter, for the
/// coverage batch scopes.
pub(crate) type BatchCoverage = BTreeMap<String, Vec<String>>;

pub(crate) fn batch_coverage(tasks: &[ResolvedTask]) -> BatchCoverage {
    let mut coverage = BatchCoverage::new();
    for task in tasks
        .iter()
        .filter(|task| task.ecosystem == Ecosystem::Cargo)
    {
        coverage
            .entry(task.task_name.clone())
            .or_default()
            .push(task.package_name.clone());
    }
    for names in coverage.values_mut() {
        names.sort();
        names.dedup();
    }
    coverage
}

fn render_batch_label(task_name: &str, package_names: &[String], use_color: bool) -> String {
    let packages = package_names.join(", ");
    if use_color {
        format!(
            "\x1b[1mcargo-batch\x1b[0m:\x1b[1;97m{task_name}\x1b[0m [\x1b[1;38;5;208mcargo\x1b[0m] \x1b[2m{{{packages}}}\x1b[0m"
        )
    } else {
        format!("cargo-batch:{task_name} [cargo] {{{packages}}}")
    }
}
