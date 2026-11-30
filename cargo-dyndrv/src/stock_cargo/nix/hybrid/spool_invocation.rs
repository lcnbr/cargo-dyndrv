//! Keep native argument bytes lossless without decimal byte arrays in the spool.
use data_encoding::BASE64;
use serde::de::Error as _;
use serde::ser::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use super::Invocation;

pub(super) fn serialize<S: Serializer>(
    invocation: &Invocation,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let Value::Object(mut fields) = serde_json::to_value(invocation).map_err(S::Error::custom)?
    else {
        return Err(S::Error::custom("expected a compiler invocation object"));
    };
    fields.insert(
        "program".into(),
        Value::String(BASE64.encode(&invocation.program)),
    );
    fields.insert(
        "arguments".into(),
        Value::Array(
            invocation
                .arguments
                .iter()
                .map(|bytes| Value::String(BASE64.encode(bytes)))
                .collect(),
        ),
    );
    fields.insert(
        "environment".into(),
        serde_json::to_value(
            invocation
                .environment
                .iter()
                .map(|(name, value)| (BASE64.encode(name), BASE64.encode(value)))
                .collect::<Vec<_>>(),
        )
        .map_err(S::Error::custom)?,
    );
    fields.serialize(serializer)
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Invocation, D::Error> {
    let mut fields = Map::<String, Value>::deserialize(deserializer)?;
    let decode = |value: &Value| -> Result<Vec<u8>, D::Error> {
        let string = value
            .as_str()
            .ok_or_else(|| D::Error::custom("expected a base64 string"))?;
        BASE64.decode(string.as_bytes()).map_err(D::Error::custom)
    };
    let field = |name| {
        fields
            .get(name)
            .ok_or_else(|| D::Error::missing_field(name))
    };
    let program = decode(field("program")?)?;
    let arguments = field("arguments")?
        .as_array()
        .ok_or_else(|| D::Error::custom("expected an argument array"))?
        .iter()
        .map(decode)
        .collect::<Result<Vec<_>, _>>()?;
    let environment = field("environment")?
        .as_array()
        .ok_or_else(|| D::Error::custom("expected an environment array"))?
        .iter()
        .map(|pair| match pair.as_array().map(Vec::as_slice) {
            Some([name, value]) => Ok((decode(name)?, decode(value)?)),
            _ => Err(D::Error::custom("expected an environment pair")),
        })
        .collect::<Result<Vec<_>, _>>()?;
    for (name, value) in [
        ("program", serde_json::to_value(program)),
        ("arguments", serde_json::to_value(arguments)),
        ("environment", serde_json::to_value(environment)),
    ] {
        fields.insert(name.into(), value.map_err(D::Error::custom)?);
    }
    serde_json::from_value(Value::Object(fields)).map_err(D::Error::custom)
}
