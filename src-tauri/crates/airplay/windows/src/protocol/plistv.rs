//! Checked binary plists. Every body from the phone goes through [`parse`]: binary only, size,
//! depth and element limits, and no panic reaches the caller (CVE-2025-60458 was a crafted
//! TEARDOWN plist that crashed UxPlay).

use plist::{Dictionary, Value};

pub const MAX_BODY: usize = 256 << 10;
const MAX_DEPTH: usize = 12;
const MAX_ITEMS: usize = 4096;

pub fn parse(body: &[u8]) -> Result<Value, String> {
    if body.len() > MAX_BODY {
        return Err(format!("plist of {} bytes is too large", body.len()));
    }
    if !body.starts_with(b"bplist00") {
        return Err("not a binary plist".into());
    }
    let r = std::panic::catch_unwind(|| Value::from_reader(std::io::Cursor::new(body)));
    let v = match r {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return Err(format!("bad plist: {e}")),
        Err(_) => return Err("bad plist".into()),
    };
    let mut items = 0;
    check(&v, 0, &mut items)?;
    Ok(v)
}

fn check(v: &Value, depth: usize, items: &mut usize) -> Result<(), String> {
    *items += 1;
    if depth > MAX_DEPTH || *items > MAX_ITEMS {
        return Err("plist nested too deep or too large".into());
    }
    match v {
        Value::Array(a) => a.iter().try_for_each(|x| check(x, depth + 1, items)),
        Value::Dictionary(d) => d.values().try_for_each(|x| check(x, depth + 1, items)),
        _ => Ok(()),
    }
}

/// A dictionary body; anything else is an error.
pub fn parse_dict(body: &[u8]) -> Result<Dictionary, String> {
    match parse(body)? {
        Value::Dictionary(d) => Ok(d),
        _ => Err("plist is not a dictionary".into()),
    }
}

pub fn to_binary(v: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    // writing into a Vec only fails for values we never build (dates out of range)
    let _ = v.to_writer_binary(&mut out);
    out
}

pub fn dict_binary(d: Dictionary) -> Vec<u8> {
    to_binary(&Value::Dictionary(d))
}

/// An integer of either sign as i128.
pub fn int(v: &Value) -> Option<i128> {
    v.as_signed_integer().map(i128::from).or_else(|| v.as_unsigned_integer().map(i128::from))
}

pub fn get_int(d: &Dictionary, key: &str) -> Option<i128> {
    d.get(key).and_then(int)
}

/// A u64 as the sender meant it: plist stores large IDs as negative signed integers.
pub fn get_u64_bits(d: &Dictionary, key: &str) -> Option<u64> {
    let v = d.get(key)?;
    v.as_unsigned_integer().or_else(|| v.as_signed_integer().map(|x| x as u64))
}

pub fn get_data<'a>(d: &'a Dictionary, key: &str) -> Option<&'a [u8]> {
    d.get(key).and_then(Value::as_data)
}

pub fn get_str<'a>(d: &'a Dictionary, key: &str) -> Option<&'a str> {
    d.get(key).and_then(Value::as_string)
}

pub fn get_bool(d: &Dictionary, key: &str) -> Option<bool> {
    d.get(key).and_then(Value::as_boolean)
}

pub fn uint(v: u64) -> Value {
    Value::Integer(v.into())
}

pub fn dict(pairs: Vec<(&str, Value)>) -> Dictionary {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

/// The `type` of every entry of `streams`, ignoring malformed entries.
pub fn stream_types(d: &Dictionary) -> Vec<i128> {
    d.get("streams")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|s| s.as_dictionary().and_then(|x| get_int(x, "type"))).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_and_garbage() {
        assert!(parse(b"").is_err());
        assert!(parse(b"bplist00").is_err());
        assert!(parse(b"<?xml version=\"1.0\"?><plist/>").is_err());
        let mut v = Value::Integer(1.into());
        for _ in 0..20 {
            v = Value::Array(vec![v]);
        }
        assert!(parse(&to_binary(&v)).unwrap_err().contains("deep"));
        let d = dict(vec![("streamConnectionID", Value::Integer((-5i64).into()))]);
        let back = parse_dict(&dict_binary(d)).unwrap();
        assert_eq!(get_u64_bits(&back, "streamConnectionID"), Some((-5i64) as u64));
    }
}
