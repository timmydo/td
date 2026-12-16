use crate::types::Recipe;

pub fn recipe() -> Recipe {
    super::system_x86_64::forge_recipe()
}
