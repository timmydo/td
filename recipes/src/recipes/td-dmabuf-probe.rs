use crate::types::Recipe;

// td-dmabuf-probe: the dmabuf boot check's guest client, a static binary
// staged only into the disposable test volume (td-dmabuf-probe/DESIGN.md).
pub fn recipe() -> Recipe {
    crate::shared::static_local_source_program(
        "td-dmabuf-probe",
        &[(
            "{src}/td-fs/src/device.rs",
            include_str!("../../../td-fs/src/device.rs"),
        )],
    )
}
