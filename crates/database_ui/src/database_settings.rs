use settings::{RegisterSetting, Settings, SettingsContent};

pub use settings::ResultsLocation;

#[derive(Debug, Clone, Copy, RegisterSetting)]
pub struct DatabaseSettings {
    pub results_location: ResultsLocation,
}

impl Settings for DatabaseSettings {
    fn from_settings(content: &SettingsContent) -> Self {
        Self {
            results_location: content
                .database
                .as_ref()
                .and_then(|database| database.results_location)
                .unwrap_or_default(),
        }
    }
}
