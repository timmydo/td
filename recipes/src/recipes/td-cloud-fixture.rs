use crate::types::Recipe;

pub fn recipe() -> Recipe {
    crate::shared::static_local_source_program("td-cloud-fixture", &[])
}
