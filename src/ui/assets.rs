//! Embedded picker SVGs. Lucide and local chevron licenses are in assets/picker-icons.
use gpui::{AssetSource, Result, SharedString};
use std::borrow::Cow;

const PICKER_ASSETS: &[(&str, &[u8])] = &[
    (
        "picker-icons/chevron-left.svg",
        include_bytes!("../../assets/picker-icons/chevron-left.svg"),
    ),
    (
        "picker-icons/chevron-right.svg",
        include_bytes!("../../assets/picker-icons/chevron-right.svg"),
    ),
    (
        "picker-icons/layout-grid.svg",
        include_bytes!("../../assets/picker-icons/layout-grid.svg"),
    ),
];

pub struct PickerAssets;
impl AssetSource for PickerAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        Ok(PICKER_ASSETS
            .iter()
            .find(|(name, _)| *name == path)
            .map(|(_, bytes)| Cow::Borrowed(*bytes)))
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        Ok(PICKER_ASSETS
            .iter()
            .filter(|(name, _)| name.starts_with(path))
            .map(|(name, _)| (*name).into())
            .collect())
    }
}
