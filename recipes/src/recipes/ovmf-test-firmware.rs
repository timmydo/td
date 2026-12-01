use crate::types::{Recipe, Step};

const PINS: &[&str] = &["ovmf-code-source", "ovmf-vars-source", "ovmf-notice-source"];

// OVMF executes only on the KVM guest CPU. The test host expands the
// verified pair in its private fixture directory.
pub fn recipe() -> Recipe {
    let copy = |file: &str, to: &str| Step::CopyFile {
        file: file.into(),
        to: to.into(),
        exec: false,
    };
    Recipe::mesboot("ovmf-test-firmware", "10.2.1")
        .inputs(PINS)
        .steps(vec![
            copy("{in:ovmf-code-source}", "{out}/code.fd.bz2"),
            copy("{in:ovmf-vars-source}", "{out}/vars.fd.bz2"),
            copy("{in:ovmf-notice-source}", "{out}/edk2-licenses.txt"),
        ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_host_fixture_consumes_guest_firmware() {
        for (name, recipe) in crate::catalog::all() {
            if name == "ovmf-test-firmware" {
                assert_eq!(recipe.inputs.as_deref().unwrap(), PINS);
                let steps = recipe.steps.unwrap();
                assert_eq!(steps.len(), PINS.len());
                assert!(steps
                    .iter()
                    .all(|s| matches!(s, Step::CopyFile { exec: false, .. })));
                continue;
            }
            for key in recipe
                .native_inputs
                .iter()
                .chain(&recipe.inputs)
                .chain(&recipe.payload_inputs)
                .flatten()
                .chain(recipe.source_input.iter())
            {
                assert!(
                    key != "ovmf-test-firmware" && !PINS.contains(&key.as_str()),
                    "{name} consumes {key}"
                );
            }
            for pin in recipe.source_pins.iter().flatten() {
                assert!(
                    !PINS.contains(&pin.key.as_str()),
                    "{name} consumes {}",
                    pin.key
                );
            }
        }
    }
}
