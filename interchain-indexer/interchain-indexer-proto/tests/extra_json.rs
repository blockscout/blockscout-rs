// SPDX-License-Identifier: LicenseRef-Blockscout

// `InterchainMessage.extra` is a `google.protobuf.Struct`, kept in a `HashMap`
// by `prost_wkt_types`. Its JSON keys must come out sorted at every level, in
// nested objects and in objects inside lists, whatever the map's order.
use interchain_indexer_proto::blockscout::interchain_indexer::v1::InterchainMessage;
use prost_wkt_types::Struct;

/// The `extra` object as it appears in the serialized message, byte for byte.
fn extra_json(message: &InterchainMessage) -> String {
    let json = serde_json::to_string(message).unwrap();
    let start = json.find("\"extra\":").expect("extra is serialized") + "\"extra\":".len();
    let rest = &json[start..];
    if rest.starts_with("null") {
        return "null".to_string();
    }
    // The test values hold no braces inside strings.
    let mut depth = 0usize;
    for (index, character) in rest.char_indices() {
        match character {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return rest[..=index].to_string();
                }
            }
            _ => {}
        }
    }
    panic!("unterminated extra object: {rest}");
}

fn message_with_extra(extra: serde_json::Value) -> InterchainMessage {
    InterchainMessage {
        extra: Some(Struct {
            fields: serde_json::from_value(extra).unwrap(),
        }),
        ..Default::default()
    }
}

#[test]
fn extra_keys_are_sorted_at_every_level() {
    // Nine keys per object: a `HashMap` iterating them in sorted order by
    // chance is a 1 in 362880 event per object.
    let message = message_with_extra(serde_json::json!({
        "zeta": "1", "eta": "2", "alpha": "3", "theta": "4", "beta": "5",
        "iota": "6", "delta": "7", "kappa": "8",
        "gamma": {
            "z": "1", "h": "2", "a": "3", "t": "4", "b": "5",
            "i": "6", "d": "7", "k": "8",
            "list": [
                {"y": true, "c": null, "x": "s", "e": "1", "w": "2",
                 "f": "3", "v": "4", "g": "5", "u": "6"},
                "plain",
                ["nested", {"q": "1", "p": "2"}]
            ]
        }
    }));

    assert_eq!(
        extra_json(&message),
        concat!(
            r#"{"alpha":"3","beta":"5","delta":"7","eta":"2","gamma":{"#,
            r#""a":"3","b":"5","d":"7","h":"2","i":"6","k":"8","#,
            r#""list":[{"c":null,"e":"1","f":"3","g":"5","u":"6","v":"4","w":"2","x":"s","y":true},"#,
            r#""plain",["nested",{"p":"2","q":"1"}]],"t":"4","z":"1"},"#,
            r#""iota":"6","kappa":"8","theta":"4","zeta":"1"}"#,
        )
    );
}

#[test]
fn absent_extra_serializes_as_null() {
    let message = InterchainMessage {
        extra: None,
        ..Default::default()
    };
    assert_eq!(extra_json(&message), "null");
}

#[test]
fn sorted_extra_deserializes_back_to_the_same_struct() {
    let message = message_with_extra(serde_json::json!({
        "op_interop": {"source": {"block_number": "1", "safety": "confirmed"}, "nonce": "0"}
    }));
    let json = serde_json::to_value(&message).unwrap();
    let round_tripped: InterchainMessage = serde_json::from_value(json).unwrap();
    assert_eq!(round_tripped.extra, message.extra);
}
