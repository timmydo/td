//! A service bundle recipe (SERVICES.md, "Building a bundle"): a service's
//! static programs and their debug companions, its manifest and its share
//! files, assembled into the bundle tree by builder-native steps and held to
//! the bundle rules by the last one. The tree is the output's `bundle/`,
//! since a store output's top-level `manifest` is an application package's.
//! `td-builder bundle` adds `provenance` and exports the tree; nothing here
//! executes.

use crate::types::{CheckRunner, Recipe, RecipeCheck, Step};
use td_engine::allocation::{self, Alloc, FormatError};
use td_engine::service_bundle as bundle;
use td_engine::target_profile;

/// A static program the bundle carries: the recipe that builds it, whose
/// output holds `bin/NAME` and `lib/debug/bin/NAME.debug`.
#[derive(Clone, Copy, Debug)]
pub struct Program {
    pub recipe: &'static str,
    pub name: &'static str,
}

/// One service's bundle. Its recipe is `<service>-bundle`.
#[derive(Clone, Copy, Debug)]
pub struct ServiceBundle {
    pub service: &'static str,
    pub version: &'static str,
    pub programs: &'static [Program],
    /// The committed manifest's text.
    pub manifest: &'static str,
    /// Files below `share/`: each name and its text.
    pub share: &'static [(&'static str, &'static str)],
    /// The share file whose td-db schema version the manifest's
    /// `state-version` must be.
    pub state_schema: Option<&'static str>,
}

#[derive(Debug)]
pub enum Refused {
    Storage,
}

impl From<allocation::Error> for Refused {
    fn from(_: allocation::Error) -> Self {
        Refused::Storage
    }
}

impl From<FormatError> for Refused {
    fn from(_: FormatError) -> Self {
        Refused::Storage
    }
}

impl ServiceBundle {
    /// The bundle's recipe. Storage the registry cannot give yields a
    /// recipe that names an input no catalog holds, so it cannot build.
    pub fn recipe(&self) -> Recipe {
        let admission = Alloc::UNLIMITED;
        match self.plan(&admission) {
            Ok((name, steps, checks)) => {
                let mut inputs = Vec::new();
                for program in self.programs {
                    // Two programs of one recipe name it once.
                    if !inputs.contains(&program.recipe)
                        && allocation::push_in(&admission, &mut inputs, program.recipe).is_err()
                    {
                        return Self::refused(self.service);
                    }
                }
                Recipe::mesboot(&name, self.version)
                    .inputs(&inputs)
                    .steps(steps)
                    .checks(checks)
            }
            Err(Refused::Storage) => Self::refused(self.service),
        }
    }

    fn refused(service: &str) -> Recipe {
        Recipe::mesboot(service, "0").native_inputs(&["service-bundle-storage-refused"])
    }

    /// The recipe's name, steps and check.
    pub fn plan(
        &self,
        admission: &Alloc,
    ) -> Result<(String, Vec<Step>, Vec<RecipeCheck>), Refused> {
        let name = allocation::format_in(
            admission,
            format_args!("{}{}", self.service, bundle::RECIPE_SUFFIX),
        )?;
        let tree = |path: &str| {
            allocation::format_in(
                admission,
                format_args!("{{out}}/{}/{path}", bundle::RECIPE_TREE),
            )
        };
        let mut steps = Vec::new();
        let mut directories = [bundle::PROGRAMS, bundle::COMPANIONS, bundle::SHARE].as_slice();
        if self.share.is_empty() {
            directories = directories.get(..2).unwrap_or_default();
        }
        for directory in directories {
            allocation::push_in(
                admission,
                &mut steps,
                Step::MkDir {
                    path: tree(directory)?,
                },
            )?;
        }
        for program in self.programs {
            let runtime = allocation::format_in(
                admission,
                format_args!(
                    "{{in:{}}}/{}/{}",
                    program.recipe,
                    bundle::PROGRAMS,
                    program.name
                ),
            )?;
            let companion = allocation::format_in(
                admission,
                format_args!(
                    "{{in:{}}}/{}/{}{}",
                    program.recipe,
                    bundle::COMPANIONS,
                    program.name,
                    bundle::COMPANION_SUFFIX
                ),
            )?;
            for (file, dest) in [(runtime, bundle::PROGRAMS), (companion, bundle::COMPANIONS)] {
                let mut files = Vec::new();
                allocation::push_in(admission, &mut files, file)?;
                allocation::push_in(
                    admission,
                    &mut steps,
                    Step::CopyFiles {
                        files,
                        dest: tree(dest)?,
                    },
                )?;
            }
        }
        let marker = self.assembly_marker(admission, &name)?;
        if !marker.is_empty() {
            let path = allocation::format_in(
                admission,
                format_args!(
                    "{{out}}/{}/lib/debug/{}",
                    bundle::RECIPE_TREE,
                    bundle::ASSEMBLY_MARKER
                ),
            )?;
            allocation::push_in(
                admission,
                &mut steps,
                Step::WriteFile {
                    path,
                    content: marker,
                    exec: false,
                },
            )?;
        }
        allocation::push_in(
            admission,
            &mut steps,
            Step::WriteFile {
                path: tree(bundle::MANIFEST)?,
                content: allocation::string_in(admission, self.manifest)?,
                exec: false,
            },
        )?;
        for (file, content) in self.share {
            let path = allocation::format_in(admission, format_args!("{}/{file}", bundle::SHARE))?;
            let path = tree(&path)?;
            allocation::push_in(
                admission,
                &mut steps,
                Step::WriteFile {
                    path,
                    content: allocation::string_in(admission, content)?,
                    exec: false,
                },
            )?;
        }
        let state_schema = match self.state_schema {
            Some(file) => Some(allocation::format_in(
                admission,
                format_args!("{}/{file}", bundle::SHARE),
            )?),
            None => None,
        };
        allocation::push_in(
            admission,
            &mut steps,
            Step::ValidateServiceBundle {
                root: allocation::format_in(
                    admission,
                    format_args!("{{out}}/{}", bundle::RECIPE_TREE),
                )?,
                service: allocation::string_in(admission, self.service)?,
                state_schema,
            },
        )?;
        let script = allocation::format_in(
            admission,
            format_args!(
                r#"
echo ">> recipe-check {name}: assemble the {service} bundle and hold it to the bundle rules"
: "${{TD_RECIPE_EVAL:=$PWD/target/release/td-recipe-eval}}"
exec "$TD_RECIPE_EVAL" check-run {name} 1
"#,
                service = self.service
            ),
        )?;
        let mut checks = Vec::new();
        allocation::push_in(
            admission,
            &mut checks,
            RecipeCheck::new(&script).with_runner(CheckRunner::BuildOnly),
        )?;
        Ok((name, steps, checks))
    }

    /// The profiler's coverage marker for the bundle's companions: every
    /// assembly exception any carried program's own output records, in
    /// the target profile's order.
    fn assembly_marker(&self, admission: &Alloc, name: &str) -> Result<String, Refused> {
        let mut marker = String::new();
        let mut index = 0usize;
        for (source, reason) in target_profile::ASSEMBLY_EXCEPTIONS {
            let carried = self.programs.iter().any(|program| {
                target_profile::output_assembly_exceptions(program.recipe)
                    .iter()
                    .any(|(held, _)| held == source)
            });
            if !carried {
                continue;
            }
            if index == 0 {
                allocation::write_fmt_in(
                    admission,
                    &mut marker,
                    format_args!("format=1\noutput={name}\n"),
                )?;
            }
            allocation::write_fmt_in(
                admission,
                &mut marker,
                format_args!(
                    "exception.{index}.source={source}\nexception.{index}.reason={reason}\n"
                ),
            )?;
            index = index.saturating_add(1);
        }
        Ok(marker)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_programs_of_one_recipe_name_it_once() {
        let bundle = ServiceBundle {
            service: "pair",
            version: "1",
            programs: &[
                Program {
                    recipe: "td-forge",
                    name: "td-forge",
                },
                Program {
                    recipe: "td-forge",
                    name: "td-forge-hook",
                },
            ],
            manifest: "",
            share: &[],
            state_schema: None,
        };
        let recipe = bundle.recipe();
        assert_eq!(recipe.name, "pair-bundle");
        assert_eq!(
            recipe.inputs.as_deref(),
            Some(&["td-forge".to_string()][..])
        );
        let steps = recipe.steps.unwrap();
        assert_eq!(
            steps
                .iter()
                .filter(|step| matches!(step, Step::CopyFiles { .. }))
                .count(),
            4
        );
        assert!(!steps.iter().any(|step| matches!(
            step,
            Step::MkDir { path } if path.ends_with("/share")
        )));
    }
}
