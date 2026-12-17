#[derive(Clone)]
pub struct PendingSwitch {
    pub name: String,
    pub value: Option<String>,
}

impl PendingSwitch {
    pub fn flag(name: &str) -> Self {
        Self {
            name: name.into(),
            value: None,
        }
    }

    pub fn with_value(name: &str, value: &str) -> Self {
        Self {
            name: name.into(),
            value: Some(value.into()),
        }
    }
}
