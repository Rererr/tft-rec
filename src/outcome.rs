//! ログに残る勝利の合図から各戦闘の結果を、試合結果ファイルから最終順位を決める。
//! 決められないものは推測せず「判定できない」にする。

use crate::marks::Outcome;
use crate::phases::{RoundKind, RoundSpan};
use serde::Deserialize;

/// 各ラウンドの結果。戦闘の無いラウンドは None。`victories` は勝利の合図の時刻（UNIX 秒）。
///
/// 戦闘の始まりから次の戦闘の始まりまでに合図があれば勝ち、無ければ敗北とする。
/// 勝っても合図が出ないことがまれにある（画面で確かめた 147 勝のうち 3 回）。モンスター戦は
/// まず負けないので、合図が無くても敗北とはせず「判定できない」にする。
/// 試合を通して合図が 1 つも無ければ、ログの書式が変わったとみなして全部「判定できない」にする。
pub fn decide(spans: &[RoundSpan], victories: &[f64]) -> Vec<Option<Outcome>> {
    let none_at_all = spans
        .first()
        .is_none_or(|first| !victories.iter().any(|v| *v >= first.start));
    spans
        .iter()
        .enumerate()
        .map(|(i, span)| {
            let from = span.planning_end?;
            let to = spans[i + 1..]
                .iter()
                .find_map(|next| next.planning_end)
                .unwrap_or(f64::INFINITY);
            Some(if victories.iter().any(|v| *v >= from && *v < to) {
                Outcome::NotDefeat
            } else if none_at_all || is_monster_round(span) {
                Outcome::Unknown
            } else {
                Outcome::Defeat
            })
        })
        .collect()
}

/// モンスターとの戦闘か（ステージ 1 と、各ステージの 7 番目）。
fn is_monster_round(span: &RoundSpan) -> bool {
    span.kind == RoundKind::Normal && (span.stage == 1 || span.index == 7)
}

#[derive(Deserialize)]
struct EogPlayer {
    #[serde(rename = "PUUID")]
    puuid: String,
    #[serde(rename = "ffaStanding")]
    ffa_standing: u32,
    /// ダブルアップで組んだ 2 人に共通の値。ほかのモードでの形が分からないので、型は決めない
    #[serde(rename = "partnerGroupId")]
    group: Option<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EogStats {
    stats_block: EogBlock,
}

#[derive(Deserialize)]
struct EogBlock {
    players: Vec<EogPlayer>,
}

/// 直近の試合の結果（TFTEoGStats.json）に基づく、自分の順位。
#[derive(Debug, PartialEq, Eq)]
pub struct Standing {
    pub rank: u32,
}

/// 試合結果から、PUUID が `puuid` の選手の順位を返す。該当が 1 人でなければ Err
/// （別の試合の結果か、自分を特定できない）。エラー文に ID は含めない。
/// ダブルアップでは同じ組の 2 人にも 1 位と 2 位のように別の値が付くので、組の順位に直す。
pub fn standing_from_eog(json: &str, puuid: &str) -> Result<Standing, String> {
    let stats: EogStats = serde_json::from_str(json.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("試合結果を読めません: {e}"))?;
    let players = &stats.stats_block.players;
    let in_pairs = players.iter().all(|p| {
        p.group.is_some()
            && players
                .iter()
                .filter(|other| other.group == p.group)
                .count()
                == 2
    });
    let mut mine = players.iter().filter(|p| p.puuid == puuid);
    match (mine.next(), mine.next()) {
        (Some(me), None) => Ok(Standing {
            rank: if in_pairs {
                me.ffa_standing.div_ceil(2)
            } else {
                me.ffa_standing
            },
        }),
        (None, _) => Err("試合結果に自分が含まれないため、順位は空欄です".into()),
        _ => Err("試合結果に自分が複数いるため、順位は空欄です".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Outcome::*;

    /// 準備 20 秒・戦闘 20 秒の戦闘を並べる。i 番目の戦闘は 40i+20 〜 40i+40
    fn combats(labels: &[(u32, u32)]) -> Vec<RoundSpan> {
        (0..labels.len())
            .map(|i| RoundSpan {
                stage: labels[i].0,
                index: labels[i].1,
                kind: RoundKind::Normal,
                start: 40.0 * i as f64,
                planning_end: Some(40.0 * i as f64 + 20.0),
                end: 40.0 * i as f64 + 40.0,
            })
            .collect()
    }

    #[test]
    fn a_combat_without_a_victory_cue_is_a_defeat() {
        let spans = combats(&[(2, 1), (2, 2), (2, 3)]);
        // 2-1 は戦闘中、2-3 は戦闘の終わりの直後に合図が出た
        let outcomes = decide(&spans, &[35.0, 121.0]);
        assert_eq!(outcomes, [Some(NotDefeat), Some(Defeat), Some(NotDefeat)]);
    }

    #[test]
    fn a_monster_round_without_a_cue_is_not_called_a_defeat() {
        let spans = combats(&[(1, 4), (2, 6), (2, 7), (3, 1)]);
        let outcomes = decide(&spans, &[155.0]);
        assert_eq!(
            outcomes,
            [Some(Unknown), Some(Defeat), Some(Unknown), Some(NotDefeat)]
        );
    }

    #[test]
    fn no_cue_in_the_whole_match_decides_nothing() {
        let spans = combats(&[(2, 1), (2, 2)]);
        assert_eq!(decide(&spans, &[]), [Some(Unknown), Some(Unknown)]);
        // 前の試合の合図は数えない
        assert_eq!(decide(&spans, &[-50.0]), [Some(Unknown), Some(Unknown)]);
    }

    #[test]
    fn a_draft_round_has_no_outcome() {
        let mut spans = combats(&[(2, 3), (2, 4), (2, 5)]);
        spans[1].kind = RoundKind::Draft;
        spans[1].planning_end = None;
        assert_eq!(
            decide(&spans, &[35.0]),
            [Some(NotDefeat), None, Some(Defeat)]
        );
    }

    const ME: &str = "fake-me-0000-aaaa-1111";
    const EOG: &str = r#"{"statsBlock":{"players":[
        {"PUUID":"fake-me-0000-aaaa-1111","ffaStanding":2,"health":-1},
        {"PUUID":"fake-a-0000-bbbb-2222","ffaStanding":1,"health":51},
        {"PUUID":"fake-b-0000-cccc-3333","ffaStanding":6,"health":-14}]}}"#;

    #[test]
    fn standing_is_looked_up_by_puuid_not_health() {
        assert_eq!(standing_from_eog(EOG, ME).unwrap(), Standing { rank: 2 });
        assert_eq!(
            standing_from_eog(EOG, "fake-b-0000-cccc-3333").unwrap(),
            Standing { rank: 6 }
        );
    }

    /// 順位順に並んだ 8 人の試合結果。`group` は順位（0 始まり）から組の番号を決める
    fn eog_with_groups(group: impl Fn(u32) -> u32) -> String {
        let players: Vec<String> = (0..8)
            .map(|i| {
                format!(
                    r#"{{"PUUID":"fake-{i}","ffaStanding":{},"partnerGroupId":{}}}"#,
                    i + 1,
                    group(i)
                )
            })
            .collect();
        format!(r#"{{"statsBlock":{{"players":[{}]}}}}"#, players.join(","))
    }

    fn ranks(json: &str) -> Vec<u32> {
        (0..8)
            .map(|i| standing_from_eog(json, &format!("fake-{i}")).unwrap().rank)
            .collect()
    }

    #[test]
    fn a_double_up_standing_is_that_of_the_pair() {
        let pairs = eog_with_groups(|i| [1, 4, 2, 3][i as usize / 2]);
        assert_eq!(ranks(&pairs), [1, 1, 2, 2, 3, 3, 4, 4]);
    }

    #[test]
    fn a_solo_standing_is_kept_whatever_its_group_is() {
        let solo = [1, 2, 3, 4, 5, 6, 7, 8];
        assert_eq!(ranks(&eog_with_groups(|_| 0)), solo);
        assert_eq!(ranks(&eog_with_groups(|i| i)), solo);
    }

    #[test]
    fn standing_needs_exactly_one_matching_player() {
        let err = standing_from_eog(EOG, "fake-nobody-0000-dddd").unwrap_err();
        assert!(!err.contains("fake-"), "{err}");
        let twice = r#"{"statsBlock":{"players":[
            {"PUUID":"fake-me-0000-aaaa-1111","ffaStanding":1},
            {"PUUID":"fake-me-0000-aaaa-1111","ffaStanding":2}]}}"#;
        assert!(standing_from_eog(twice, ME).is_err());
        assert!(standing_from_eog("{", ME).is_err());
        assert!(standing_from_eog(&format!("\u{feff}{EOG}"), ME).is_ok());
    }
}
