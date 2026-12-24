use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub os: String,
    pub version: String,
    pub app_type: String,
    pub build_type: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn sorted_keys(value: &Value) -> Vec<String> {
        let mut keys: Vec<String> = value
            .as_object()
            .expect("expected a JSON object")
            .keys()
            .cloned()
            .collect();
        keys.sort();
        keys
    }

    fn sample_device() -> DeviceInfo {
        DeviceInfo {
            id: "3f2a".to_string(),
            name: "workstation".to_string(),
            os: "linux".to_string(),
            version: "1.4.0".to_string(),
            app_type: "gtk".to_string(),
            build_type: "release".to_string(),
        }
    }

    #[test]
    fn device_info_default_leaves_every_field_empty() {
        let device = DeviceInfo::default();
        assert_eq!(device.id, "");
        assert_eq!(device.name, "");
        assert_eq!(device.os, "");
        assert_eq!(device.version, "");
        assert_eq!(device.app_type, "");
        assert_eq!(device.build_type, "");
    }

    #[test]
    fn device_info_json_field_names_are_stable() {
        let value = serde_json::to_value(sample_device()).unwrap();
        assert_eq!(
            sorted_keys(&value),
            vec!["app_type", "build_type", "id", "name", "os", "version"]
        );
        assert_eq!(value["app_type"], json!("gtk"));
        assert_eq!(value["build_type"], json!("release"));
        assert_eq!(value["id"], json!("3f2a"));
    }

    #[test]
    fn device_info_round_trips_through_json() {
        let original = sample_device();
        let text = serde_json::to_string(&original).unwrap();
        let restored: DeviceInfo = serde_json::from_str(&text).unwrap();
        assert_eq!(restored.id, original.id);
        assert_eq!(restored.name, original.name);
        assert_eq!(restored.os, original.os);
        assert_eq!(restored.version, original.version);
        assert_eq!(restored.app_type, original.app_type);
        assert_eq!(restored.build_type, original.build_type);
    }

    #[test]
    fn device_info_rejects_json_with_a_missing_field() {
        let text = r#"{"id":"3f2a","name":"n","os":"linux","version":"1","app_type":"gtk"}"#;
        assert!(serde_json::from_str::<DeviceInfo>(text).is_err());
    }
}
