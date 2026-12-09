use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use pixi_build_backend::generated_recipe::BackendConfig;
use rattler_conda_types::PackageName;
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Deserialize, Serialize, Clone)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct CMakeBackendConfig {
    /// Extra args for CMake invocation
    #[serde(default)]
    pub extra_args: Vec<String>,
    /// Environment Variables
    #[serde(default)]
    pub env: IndexMap<String, String>,
    /// Deprecated. Setting this has no effect; debug data is always written to
    /// the `debug` subdirectory of the work directory.
    #[serde(alias = "debug_dir")]
    pub debug_dir: Option<PathBuf>,
    /// Extra input globs to include in addition to the default ones
    #[serde(default)]
    pub extra_input_globs: Vec<String>,
    /// List of compilers to use (e.g., ["c", "cxx", "cuda"])
    /// If not specified, a default will be used
    pub compilers: Option<Vec<String>>,
    /// Run exports of the build and host dependencies to ignore, like
    /// `requirements.ignore_run_exports` of a rattler-build recipe
    #[serde(default)]
    pub ignore_run_exports: IgnoreRunExportsConfig,
}

/// Run exports to leave out of the host and run requirements.
#[derive(Debug, Default, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct IgnoreRunExportsConfig {
    /// Ignore every run export of these packages
    #[serde(default)]
    pub from_package: Vec<PackageName>,
    /// Ignore the run exports that add these packages
    #[serde(default)]
    pub by_name: Vec<PackageName>,
}

impl IgnoreRunExportsConfig {
    fn is_empty(&self) -> bool {
        self.from_package.is_empty() && self.by_name.is_empty()
    }
}

impl BackendConfig for CMakeBackendConfig {
    fn debug_dir(&self) -> Option<&Path> {
        self.debug_dir.as_deref()
    }

    /// Merge this configuration with a target-specific configuration.
    /// Target-specific values override base values using the following rules:
    /// - extra_args: Platform-specific completely replaces base
    /// - env: Platform env vars override base, others merge
    /// - extra_input_globs: Platform-specific completely replaces base
    /// - compilers: Platform-specific completely replaces base
    /// - ignore_run_exports: Platform-specific completely replaces base
    fn merge_with_target_config(&self, target_config: &Self) -> miette::Result<Self> {
        Ok(Self {
            extra_args: if target_config.extra_args.is_empty() {
                self.extra_args.clone()
            } else {
                target_config.extra_args.clone()
            },
            env: {
                let mut merged_env = self.env.clone();
                merged_env.extend(target_config.env.clone());
                merged_env
            },
            debug_dir: self.debug_dir.clone(),
            extra_input_globs: if target_config.extra_input_globs.is_empty() {
                self.extra_input_globs.clone()
            } else {
                target_config.extra_input_globs.clone()
            },
            compilers: target_config
                .compilers
                .clone()
                .or_else(|| self.compilers.clone()),
            ignore_run_exports: if target_config.ignore_run_exports.is_empty() {
                self.ignore_run_exports.clone()
            } else {
                target_config.ignore_run_exports.clone()
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use pixi_build_backend::generated_recipe::BackendConfig;
    use serde_json::json;
    use std::path::PathBuf;

    use super::{CMakeBackendConfig, IgnoreRunExportsConfig};

    #[test]
    fn test_ensure_deserialize_from_empty() {
        let json_data = json!({});
        serde_json::from_value::<CMakeBackendConfig>(json_data).unwrap();
    }

    #[test]
    fn test_merge_with_target_config() {
        let mut base_env = indexmap::IndexMap::new();
        base_env.insert("BASE_VAR".to_string(), "base_value".to_string());
        base_env.insert("SHARED_VAR".to_string(), "base_shared".to_string());

        let base_config = CMakeBackendConfig {
            extra_args: vec!["--base-arg".to_string()],
            env: base_env,
            debug_dir: Some(PathBuf::from("/base/debug")),
            extra_input_globs: vec!["*.base".to_string()],
            compilers: Some(vec!["cxx".to_string()]),
            ignore_run_exports: IgnoreRunExportsConfig {
                from_package: vec!["x86_64-microarch-level".parse().unwrap()],
                by_name: vec![],
            },
        };

        let mut target_env = indexmap::IndexMap::new();
        target_env.insert("TARGET_VAR".to_string(), "target_value".to_string());
        target_env.insert("SHARED_VAR".to_string(), "target_shared".to_string());

        let target_config = CMakeBackendConfig {
            extra_args: vec!["--target-arg".to_string()],
            env: target_env,
            debug_dir: None,
            extra_input_globs: vec!["*.target".to_string()],
            compilers: Some(vec!["c".to_string(), "cuda".to_string()]),
            ignore_run_exports: IgnoreRunExportsConfig {
                from_package: vec![],
                by_name: vec!["libzlib".parse().unwrap()],
            },
        };

        let merged = base_config
            .merge_with_target_config(&target_config)
            .unwrap();

        // extra_args should be completely overridden
        assert_eq!(merged.extra_args, vec!["--target-arg".to_string()]);

        // env should merge with target taking precedence
        assert_eq!(merged.env.get("BASE_VAR"), Some(&"base_value".to_string()));
        assert_eq!(
            merged.env.get("TARGET_VAR"),
            Some(&"target_value".to_string())
        );
        assert_eq!(
            merged.env.get("SHARED_VAR"),
            Some(&"target_shared".to_string())
        );

        // debug_dir should use base value
        assert_eq!(merged.debug_dir, Some(PathBuf::from("/base/debug")));

        // extra_input_globs should be completely overridden
        assert_eq!(merged.extra_input_globs, vec!["*.target".to_string()]);

        // compilers should be completely overridden by target
        assert_eq!(
            merged.compilers,
            Some(vec!["c".to_string(), "cuda".to_string()])
        );

        // ignore_run_exports should be completely overridden by target
        assert_eq!(merged.ignore_run_exports, target_config.ignore_run_exports);
    }

    #[test]
    fn test_merge_with_empty_target_config() {
        let mut base_env = indexmap::IndexMap::new();
        base_env.insert("BASE_VAR".to_string(), "base_value".to_string());

        let base_config = CMakeBackendConfig {
            extra_args: vec!["--base-arg".to_string()],
            env: base_env,
            debug_dir: Some(PathBuf::from("/base/debug")),
            extra_input_globs: vec!["*.base".to_string()],
            compilers: Some(vec!["cxx".to_string()]),
            ignore_run_exports: IgnoreRunExportsConfig {
                from_package: vec!["x86_64-microarch-level".parse().unwrap()],
                by_name: vec![],
            },
        };

        let empty_target_config = CMakeBackendConfig::default();

        let merged = base_config
            .merge_with_target_config(&empty_target_config)
            .unwrap();

        // Should keep base values when target is empty
        assert_eq!(merged.extra_args, vec!["--base-arg".to_string()]);
        assert_eq!(merged.env.get("BASE_VAR"), Some(&"base_value".to_string()));
        assert_eq!(merged.debug_dir, Some(PathBuf::from("/base/debug")));
        assert_eq!(merged.extra_input_globs, vec!["*.base".to_string()]);
        assert_eq!(merged.compilers, Some(vec!["cxx".to_string()]));
        assert_eq!(merged.ignore_run_exports, base_config.ignore_run_exports);
    }

    #[test]
    fn test_deserialize_ignore_run_exports() {
        let config = serde_json::from_value::<CMakeBackendConfig>(json!({
            "ignore-run-exports": {
                "from-package": ["x86_64-microarch-level"],
                "by-name": ["libzlib"],
            }
        }))
        .unwrap();
        assert_eq!(
            config.ignore_run_exports,
            IgnoreRunExportsConfig {
                from_package: vec!["x86_64-microarch-level".parse().unwrap()],
                by_name: vec!["libzlib".parse().unwrap()],
            }
        );
    }
}
