//! TFT.log から自分の PUUID を取り出す。値は試合結果との照合にだけ使い、出力も保存もしない
//! （エラー文にも含めない）。

use std::collections::BTreeSet;

/// 報酬通知（`cap.rewards`）の payload にある購入者の ID。`\"purchaserId\":\"…\"` の形でも現れる。
const PURCHASER: &[u8] = b"purchaserId";
/// 未処理の XMPP 宛先。JID の先頭（`@` の前）が PUUID。
const IQ_TO: &[u8] = b"unhandled xmpp stanza: <iq to='";
/// `null` などの値を ID と取り違えないための下限
const MIN_ID_LEN: usize = 16;

fn is_id_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

/// `needle` の直後から始まる部分を、ログの出現ごとに返す。
fn after_each<'a>(log: &'a [u8], needle: &'a [u8]) -> impl Iterator<Item = &'a [u8]> {
    let mut from = 0;
    std::iter::from_fn(move || {
        let at = log[from..]
            .windows(needle.len())
            .position(|w| w == needle)?;
        let rest = &log[from + at + needle.len()..];
        from += at + needle.len();
        Some(rest)
    })
}

fn leading_id(bytes: &[u8]) -> &[u8] {
    let len = bytes.iter().take_while(|b| is_id_byte(**b)).count();
    &bytes[..len]
}

/// ログの 2 種類の手がかりから、自分の PUUID を 1 つに決める。
/// 手がかりが無い・異なる値が混ざるときは Err（推測しない）。
pub fn own_puuid(log: &[u8]) -> Result<String, String> {
    let mut found: BTreeSet<&[u8]> = BTreeSet::new();
    for rest in after_each(log, PURCHASER) {
        let value = rest
            .iter()
            .position(|b| !matches!(b, b'\\' | b'"' | b':' | b' '))
            .map_or(&[][..], |i| &rest[i..]);
        let id = leading_id(value);
        if id.len() >= MIN_ID_LEN {
            found.insert(id);
        }
    }
    for rest in after_each(log, IQ_TO) {
        let id = leading_id(rest);
        if id.len() >= MIN_ID_LEN && rest.get(id.len()) == Some(&b'@') {
            found.insert(id);
        }
    }
    let mut ids = found.into_iter();
    match (ids.next(), ids.next()) {
        (Some(id), None) => Ok(String::from_utf8_lossy(id).into_owned()),
        (None, _) => Err("ログに自分の ID の手がかりが無いため、順位は空欄です".into()),
        _ => Err("ログの手がかりが異なる ID を示すため、順位は空欄です".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: &str = "fake-me-0000-aaaa-1111";
    const OTHER: &str = "fake-other-9999-zzzz-2222";

    fn rewards(id: &str) -> String {
        format!(
            r#"[t] IOPRms: Received RMS message for 'cap.rewards' payload '{{"purchaserId":"{id}","recipientId":"{OTHER}","transactionId":"x"}}'"#
        )
    }

    fn escaped_rewards(id: &str) -> String {
        format!(
            r#"{{"service":"cap.rewards","payload":"{{\"purchaserId\":\"{id}\",\"recipientId\":\"{OTHER}\"}}"}}"#
        )
    }

    fn iq(id: &str) -> String {
        format!(
            "[t] Warning: chat: unhandled xmpp stanza: <iq to='{id}@jp1.pvp.net/RC-1' from='1@x'"
        )
    }

    #[test]
    fn both_kinds_of_line_give_the_same_id() {
        let log = [
            rewards(ME),
            escaped_rewards(ME),
            iq(ME),
            "other line".into(),
        ]
        .join("\n");
        assert_eq!(own_puuid(log.as_bytes()).unwrap(), ME);
    }

    #[test]
    fn either_cue_alone_is_enough() {
        assert_eq!(own_puuid(rewards(ME).as_bytes()).unwrap(), ME);
        assert_eq!(own_puuid(iq(ME).as_bytes()).unwrap(), ME);
    }

    #[test]
    fn disagreeing_cues_give_no_id() {
        let log = [rewards(ME), iq(OTHER)].join("\n");
        let err = own_puuid(log.as_bytes()).unwrap_err();
        assert!(!err.contains(ME) && !err.contains(OTHER), "{err}");
    }

    #[test]
    fn no_cue_gives_no_id() {
        assert!(own_puuid(b"nothing here\n").is_err());
        // 値が ID でない・JID の形でないものは数えない
        let log = r#"{"purchaserId":null} unhandled xmpp stanza: <iq to='short@x' unhandled xmpp stanza: <iq to='fake-me-0000-aaaa-1111 no-at'"#;
        assert!(own_puuid(log.as_bytes()).is_err());
    }
}
