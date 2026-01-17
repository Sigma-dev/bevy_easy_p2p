use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct FirestoreStringValue {
    #[serde(rename = "stringValue")]
    pub string_value: String,
}

impl Default for FirestoreStringValue {
    fn default() -> Self {
        Self {
            string_value: String::new(),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct FirestoreMapFields<T> {
    #[serde(default)]
    pub fields: HashMap<String, T>,
}

impl<T> Default for FirestoreMapFields<T> {
    fn default() -> Self {
        Self {
            fields: HashMap::new(),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct FirestoreMapValue<T: Default> {
    #[serde(rename = "mapValue")]
    pub map_value: FirestoreMapFields<T>,
}

impl<T: Default> Default for FirestoreMapValue<T> {
    fn default() -> Self {
        Self {
            map_value: FirestoreMapFields::default(),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct FirestoreRoomFields {
    #[serde(default)]
    pub offers: FirestoreMapValue<FirestoreStringValue>,
    #[serde(default)]
    pub answers: FirestoreMapValue<FirestoreStringValue>,
    #[serde(default)]
    pub peers: FirestoreMapValue<FirestoreStringValue>,
    #[serde(default, rename = "hostId")]
    pub host_id: FirestoreStringValue,
    #[serde(default)]
    pub signals: FirestoreMapValue<FirestoreMapValue<FirestoreStringValue>>,
    #[serde(default)]
    pub kicks: FirestoreMapValue<FirestoreStringValue>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct FirestoreRoomDoc {
    #[serde(default)]
    pub fields: FirestoreRoomFields,
}
