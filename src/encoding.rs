use crate::cache::{FxBuildHasher, FxHashSet};
use encoding_rs::EUC_JP;
use std::borrow::Cow;

/// UTF-8 として解釈した文字列が、実際には EUC-JP の 2 バイト漢字（第 1 バイト `0xC2..=0xDF`, 第 2 バイト `0xA1..=0xBF`:
/// 例: 「的」`0xC5 0xAA`, 「中」`0xC3 0xBE`, 「比」`0xC8 0xBE` 等）が 2 バイト UTF-8（`U+0080..=U+07FF` のラテン拡張文字等）に
/// 偶然ビット列一致した偽陽性でないかを判定する。
/// UTF-8 規格（RFC 3629）上、`U+0080..=U+07FF` の文字は先頭バイト `0xC2..=0xDF` と完全 1 対 1 対応し、
/// 1/3/4 バイト UTF-8（ASCII・日本語仮名・漢字・全角記号・絵文字）には `0xC2..=0xDF` のバイトが一切出現しないため、
/// 可変長 `chars()` デコードを省き NEON SIMD 自動ベクトル化される単一バイト範囲検査で判定する。
#[inline]
fn is_genuine_utf8(s: &str) -> bool {
    !s.as_bytes().iter().any(|&b| (0xC2..=0xDF).contains(&b))
}

/// Decode bytes that may be EUC-JP or already UTF-8 into a UTF-8 String or slice.
/// Returns Cow::Borrowed for UTF-8 bytes to avoid unnecessary heap allocation.
pub fn decode_euc_or_utf8(bytes: &[u8]) -> Cow<'_, str> {
    if let Ok(s) = std::str::from_utf8(bytes)
        && is_genuine_utf8(s)
    {
        return Cow::Borrowed(s);
    }
    let (cow, _, _) = EUC_JP.decode(bytes);
    cow
}

/// Encode a UTF-8 string to EUC-JP bytes without extra allocation when ASCII.
pub fn encode_euc_jp_cow(text: &str) -> Cow<'_, [u8]> {
    let (cow, _, _) = EUC_JP.encode(text);
    cow
}

/// Encode a UTF-8 string to EUC-JP bytes. Unmappable chars are replaced.
pub fn encode_euc_jp(text: &str) -> Vec<u8> {
    encode_euc_jp_cow(text).into_owned()
}

#[inline]
fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[inline]
fn decode_hex_byte(hi: u8, lo: u8) -> Option<u8> {
    Some((decode_hex_nibble(hi)? << 4) | decode_hex_nibble(lo)?)
}

/// `yaskkserv2` が EUC 辞書モード時に EUC 非対応文字へ付与する `&#x<UTF-8バイト列hex>`
/// （末尾セミコロンなし。例: `&#xf09f97be` → `🗾`）を通常の UTF-8 バイト列へ復元する。
/// 通常の HTML/XML 数値参照（末尾 `;` 付き、例: `&#x1f5fe;`）や EUC 3 バイト列（`0x8F` 先頭）等はそのまま残す。
fn unescape_yaskkserv2_utf8_hex(bytes: &[u8]) -> Cow<'_, [u8]> {
    if memchr::memchr(b'&', bytes).is_none() {
        return Cow::Borrowed(bytes);
    }

    let mut out: Option<Vec<u8>> = None;
    let mut copied_until = 0usize;
    let mut i = 0usize;

    while let Some(rel) = memchr::memchr(b'&', &bytes[i..]) {
        let pos = i + rel;
        if bytes[pos..].starts_with(b"&#x")
            && let Some(&h0) = bytes.get(pos + 3)
            && let Some(&h1) = bytes.get(pos + 4)
            && let Some(b0) = decode_hex_byte(h0, h1)
        {
            let expected_len = match b0 {
                0xC2..=0xDF => Some(2usize),
                0xE0..=0xEF => Some(3usize),
                0xF0..=0xF4 => Some(4usize),
                _ => None,
            };

            if let Some(len) = expected_len {
                let hex_start = pos + 3;
                let hex_end = hex_start + len * 2;
                if hex_end <= bytes.len() && bytes.get(hex_end) != Some(&b';') {
                    let mut decoded = [0u8; 4];
                    decoded[0] = b0;
                    let mut valid_hex = true;
                    for j in 1..len {
                        let Some(b) =
                            decode_hex_byte(bytes[hex_start + j * 2], bytes[hex_start + j * 2 + 1])
                        else {
                            valid_hex = false;
                            break;
                        };
                        decoded[j] = b;
                    }
                    if valid_hex
                        && let Ok(s) = std::str::from_utf8(&decoded[..len])
                        && let Some(ch) = s.chars().next()
                        && ch.len_utf8() == len
                        && !ch.is_control()
                        && ch != '\u{FFFD}'
                    {
                        let buf = out.get_or_insert_with(|| Vec::with_capacity(bytes.len()));
                        buf.extend_from_slice(&bytes[copied_until..pos]);
                        buf.extend_from_slice(s.as_bytes());
                        i = hex_end;
                        copied_until = hex_end;
                        continue;
                    }
                }
            }
        }
        i = pos + 1;
    }

    match out {
        None => Cow::Borrowed(bytes),
        Some(mut buf) => {
            buf.extend_from_slice(&bytes[copied_until..]);
            Cow::Owned(buf)
        }
    }
}

/// Convert an skkserv response body from EUC-JP to UTF-8 bytes.
/// Protocol framing (`1`, `4`, `/`, spaces, newlines) is ASCII and preserved.
pub fn response_euc_to_utf8(response: &[u8]) -> Vec<u8> {
    if response.is_empty() {
        return Vec::new();
    }
    // すでに正当な UTF-8（ASCII のみ、または 3〜4 バイト UTF-8 日本語）であれば、そのまま返す。
    // ※ EUC-JP の「的」(0xC5 0xAA) 等は 2 バイト UTF-8 (U+016A 'Ū') として from_utf8 を通過するため is_genuine_utf8 で除外する。
    if let Ok(s) = std::str::from_utf8(response)
        && is_genuine_utf8(s)
    {
        return unescape_yaskkserv2_utf8_hex(response).into_owned();
    }
    // EUC-JP のマルチバイトコード (0xA1..=0xFE) は ASCII 記号 (0x00..=0x7F: '/', '1', '4', '\n') と
    // バイト値が衝突しないため、一括デコードするだけで区切り文字を完全に維持した UTF-8 バイト列が得られる。
    let (cow, _, _) = EUC_JP.decode(response);
    match unescape_yaskkserv2_utf8_hex(cow.as_bytes()) {
        Cow::Borrowed(_) => match cow {
            Cow::Borrowed(s) => s.as_bytes().to_vec(),
            Cow::Owned(s) => s.into_bytes(),
        },
        Cow::Owned(unescaped) => unescaped,
    }
}

/// EUC-JP 専用バックエンド（yaskkserv2 等）のレスポンスを UTF-8 へ変換する。
/// ASCII のみの場合は SIMD 最適化された `is_ascii()` 判定のみで即返却し、
/// `from_utf8` / `is_genuine_utf8` の走査と所有権変換時の二重コピーを回避する。
pub fn decode_euc_response_to_utf8(response: &[u8]) -> Vec<u8> {
    if response.is_empty() {
        return Vec::new();
    }
    if response.is_ascii() {
        return unescape_yaskkserv2_utf8_hex(response).into_owned();
    }
    let (cow, _, _) = EUC_JP.decode(response);
    match unescape_yaskkserv2_utf8_hex(cow.as_bytes()) {
        Cow::Borrowed(_) => match cow {
            Cow::Borrowed(s) => s.as_bytes().to_vec(),
            Cow::Owned(s) => s.into_bytes(),
        },
        Cow::Owned(unescaped) => unescaped,
    }
}

/// プール接続の再利用スクラッチ `out` を活用して EUC-JP バックエンド応答を UTF-8（末尾 `\n` 保証）へ変換する。
/// - 純 ASCII（`4\n` 等、`&` を含まず末尾 `\n` 済み）の場合は `out` を使わず `response` をそのままゼロコピー返却する。
/// - マルチバイト EUC-JP の場合は `out` の既存キャパシティへ直接 SIMD デコードし、定常時のヒープ確保をゼロ化する。
pub(crate) fn decode_euc_response_to_utf8_scratch<'a>(
    response: &'a [u8],
    out: &'a mut String,
) -> &'a [u8] {
    if response.is_empty() {
        out.clear();
        out.push('\n');
        return out.as_bytes();
    }
    if response.is_ascii() {
        if response.ends_with(b"\n") && memchr::memchr(b'&', response).is_none() {
            return response;
        }
        out.clear();
        match unescape_yaskkserv2_utf8_hex(response) {
            Cow::Borrowed(b) => {
                if let Ok(s) = std::str::from_utf8(b) {
                    out.push_str(s);
                }
            }
            Cow::Owned(v) => {
                if let Ok(s) = std::str::from_utf8(&v) {
                    out.push_str(s);
                }
            }
        }
        if !out.ends_with('\n') {
            out.push('\n');
        }
        return out.as_bytes();
    }

    out.clear();
    let mut decoder = EUC_JP.new_decoder_without_bom_handling();
    if let Some(max_len) = decoder.max_utf8_buffer_length(response.len()) {
        out.reserve(max_len.saturating_add(1));
        let _ = decoder.decode_to_string(response, out, true);
    } else {
        let (cow, _, _) = EUC_JP.decode(response);
        out.push_str(&cow);
    }

    if let Cow::Owned(unescaped) = unescape_yaskkserv2_utf8_hex(out.as_bytes())
        && let Ok(s) = String::from_utf8(unescaped)
    {
        *out = s;
    }
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.as_bytes()
}

/// レスポンスバイト列から第1候補（最初の / と / の間）をゼロアロケーションで抽出
/// NEON 128-bit SIMD (`memchr2`) により高速にデリミタを検出する。
#[inline]
pub fn extract_first_candidate(response: &[u8]) -> Option<&str> {
    if !response.starts_with(b"1/") {
        return None;
    }
    let rest = &response[2..];
    let end = memchr::memchr2(b'/', b'\n', rest)?;
    let first = &rest[..end];
    if first.is_empty() {
        return None;
    }
    std::str::from_utf8(first).ok()
}

/// レスポンスバイト列に2つ以上の候補が含まれているかをゼロアロケーションで高速判定する。
/// 単一候補（例: `1/東京/\n`）の場合は false を返し、パース・並び替えを完全スキップできる。
#[inline]
pub fn has_multiple_candidates(response: &[u8]) -> bool {
    if !response.starts_with(b"1/") {
        return false;
    }
    let rest = &response[2..];
    if let Some(first_end) = memchr::memchr(b'/', rest) {
        let after_first = &rest[first_end + 1..];
        memchr::memchr(b'/', after_first).is_some()
    } else {
        false
    }
}

/// レスポンスバイト列に角括弧ブロック（例: `/[っ/思/]/`）が含まれているかを判定する。
/// 角括弧ブロックを含むレスポンスに対して単純なスラッシュ分割ソートを行うとブロック構造が破壊されるため、
/// この判定を用いて並び替えを安全にスキップする。
#[cfg(test)]
#[inline]
pub fn contains_bracket_block(response: &[u8]) -> bool {
    memchr::memchr2(b'[', b']', response).is_some()
}

/// 本物の SKK 送り仮名角括弧ブロック（例: `/[れ/切/]/`, `/[っ/思/]/`）が含まれているかを判定する。
/// `1/「/」/[/]/\n` のような単体記号候補の `[` / `]` と区別するため、
/// `/[` の直後に `/`・`\n`・`]` 以外のバイトが 1 バイト以上続く場合のみ true を返す。
#[inline]
pub fn contains_okuri_bracket_block(response: &[u8]) -> bool {
    for idx in memchr::memchr_iter(b'[', response) {
        if idx > 0
            && response[idx - 1] == b'/'
            && let Some(&next) = response.get(idx + 1)
            && !matches!(next, b'/' | b'\n' | b']')
        {
            return true;
        }
    }
    false
}

/// スラッシュ区切りレスポンス（`1/.../\n`）からヒープ確保なしで借用候補（`&'a str`）を順次返すイテレータ。
pub struct CandidatesBorrowedIter<'a> {
    body: &'a [u8],
    slashes: memchr::Memchr<'a>,
    prev: usize,
    done: bool,
}

impl<'a> Iterator for CandidatesBorrowedIter<'a> {
    type Item = &'a str;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        for slash_idx in self.slashes.by_ref() {
            let prev = self.prev;
            self.prev = slash_idx + 1;
            if slash_idx > prev
                && let Ok(s) = std::str::from_utf8(&self.body[prev..slash_idx])
            {
                return Some(s);
            }
        }
        self.done = true;
        if self.prev < self.body.len()
            && let Ok(s) = std::str::from_utf8(&self.body[self.prev..])
        {
            return Some(s);
        }
        None
    }
}

/// レスポンスバイト列からヒープ確保なしで借用スライスの候補を走査するイテレータを返す。
/// NEON 128-bit SIMD (`memchr_iter`) によりスラッシュ区切りを高速走査する。
#[inline]
pub fn iter_candidates_borrowed(response: &[u8]) -> CandidatesBorrowedIter<'_> {
    if !response.starts_with(b"1") {
        return CandidatesBorrowedIter {
            body: &[],
            slashes: memchr::memchr_iter(b'/', &[]),
            prev: 0,
            done: true,
        };
    }
    let body = response[1..].strip_suffix(b"\n").unwrap_or(&response[1..]);
    CandidatesBorrowedIter {
        body,
        slashes: memchr::memchr_iter(b'/', body),
        prev: 0,
        done: false,
    }
}

/// レスポンスバイト列から借用スライスの候補リスト（ゼロコピー）を抽出
/// NEON 128-bit SIMD (`memchr_iter`) によりスラッシュ区切りを一括高速走査する。
#[inline]
pub fn parse_candidates_borrowed(response: &[u8]) -> Vec<&str> {
    iter_candidates_borrowed(response).collect()
}

/// レスポンスバイト列から候補リストをパースする。
/// SKKの送りあり辞書エントリ（例: `1/[っ/思/]/重/御持/想;注釈/`）に含まれる
/// 角括弧ブロック `[送り仮名/候補...]` も適切に展開し、語幹候補を抽出する。
#[cfg(test)]
pub fn parse_candidates_unpacked(response: &[u8]) -> Vec<String> {
    parse_candidates_unpacked_borrowed(response)
        .into_iter()
        .map(|s| s.to_string())
        .collect()
}

/// 角括弧ブロックを展開し、完全ゼロアロケーション（借用スライス）で候補を抽出する。
pub fn parse_candidates_unpacked_borrowed(response: &[u8]) -> Vec<&str> {
    if !response.starts_with(b"1") {
        return Vec::new();
    }
    let body = response[1..].strip_suffix(b"\n").unwrap_or(&response[1..]);
    if let Ok(body_str) = std::str::from_utf8(body) {
        parse_candidates_from_str_borrowed(body_str)
    } else {
        Vec::new()
    }
}

/// 16 件までは軽量な線形探索、16 件超で `FxHashSet` を遅延構築して重複排除を行うヘルパー。
pub(crate) fn push_unique_str<'a>(
    cands: &mut Vec<&'a str>,
    seen: &mut Option<FxHashSet<&'a str>>,
    item: &'a str,
) {
    if item.is_empty() {
        return;
    }
    if let Some(set) = seen.as_mut() {
        if set.insert(item) {
            cands.push(item);
        }
        return;
    }
    if cands.contains(&item) {
        return;
    }
    if cands.len() >= 16 {
        let mut set = FxHashSet::with_capacity_and_hasher(cands.len() * 2, FxBuildHasher::default());
        for &existing in cands.iter() {
            set.insert(existing);
        }
        set.insert(item);
        *seen = Some(set);
    }
    cands.push(item);
}

fn parse_candidates_from_str_borrowed(body_str: &str) -> Vec<&str> {
    let mut cands = Vec::new();
    let mut seen = None;
    let mut in_block = false;

    for part in body_str.split('/') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }

        if part.starts_with('[') && part.len() > 1 {
            in_block = true;
            // `[okuri` または `[[okuri` などのヘッダをスキップ
            continue;
        }

        if in_block {
            if let Some(cand) = part.strip_suffix(']') {
                let cand = cand.trim();
                push_unique_str(&mut cands, &mut seen, cand);
                in_block = false;
            } else {
                push_unique_str(&mut cands, &mut seen, part);
            }
        } else {
            push_unique_str(&mut cands, &mut seen, part);
        }
    }
    cands
}

/// Format a list of borrowed candidate strings into an skkserv response.
pub fn format_candidates_response_str(candidates: &[&str]) -> Vec<u8> {
    if candidates.is_empty() {
        return b"4\n".to_vec();
    }
    let total_len: usize = candidates.iter().map(|c| c.len() + 1).sum();
    let mut out = Vec::with_capacity(total_len + 3);
    out.push(b'1');
    for cand in candidates {
        out.push(b'/');
        out.extend_from_slice(cand.as_bytes());
    }
    out.push(b'/');
    out.push(b'\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn euc_roundtrip_ascii() {
        let s = "hello";
        assert_eq!(decode_euc_or_utf8(&encode_euc_jp(s)), s);
    }

    #[test]
    fn response_candidates_euc_to_utf8() {
        // "あ" in EUC-JP is A4 A2
        let mut resp = vec![b'1', b'/'];
        resp.extend_from_slice(&[0xA4, 0xA2]);
        resp.extend_from_slice(b"/\n");
        let utf8 = response_euc_to_utf8(&resp);
        assert_eq!(utf8, b"1/\xe3\x81\x82/\n");
    }

    #[test]
    fn response_not_found_plain() {
        assert_eq!(response_euc_to_utf8(b"4\n"), b"4\n");
    }

    #[test]
    fn decode_midashi_euc_jp() {
        // "あい" in EUC-JP
        let midashi = [0xA4, 0xA2, 0xA4, 0xA4];
        assert_eq!(decode_euc_or_utf8(&midashi), "あい");
    }

    #[test]
    fn test_merge_candidates_borrowed() {
        let primary = vec!["あい", "愛"];
        let fallback = vec!["愛", "相", "藍"];
        let mut merged = primary;
        for cand in fallback {
            if !merged.contains(&cand) {
                merged.push(cand);
            }
        }
        assert_eq!(merged, vec!["あい", "愛", "相", "藍"]);

        let formatted = format_candidates_response_str(&merged);
        assert_eq!(formatted, "1/あい/愛/相/藍/\n".as_bytes());

        let parsed = parse_candidates_borrowed(&formatted);
        assert_eq!(parsed, merged);
    }

    #[test]
    fn test_extract_first_candidate() {
        assert_eq!(
            extract_first_candidate("1/東京/Tokyo/tokyo/\n".as_bytes()),
            Some("東京")
        );
        assert_eq!(extract_first_candidate("1/服/\n".as_bytes()), Some("服"));
        assert_eq!(extract_first_candidate(b"4\n"), None);
        assert_eq!(extract_first_candidate(b"1/\n"), None);

        assert!(has_multiple_candidates("1/東京/Tokyo/\n".as_bytes()));
        assert!(!has_multiple_candidates("1/服/\n".as_bytes()));
        assert!(!has_multiple_candidates(b"4\n"));

        assert!(contains_bracket_block("1/[っ/思/]/重/\n".as_bytes()));
        assert!(!contains_bracket_block("1/東京/Tokyo/\n".as_bytes()));
    }

    #[test]
    fn test_parse_candidates_borrowed() {
        let resp = "1/着/切/伐/\n".as_bytes();
        let borrowed = parse_candidates_borrowed(resp);
        assert_eq!(borrowed, vec!["着", "切", "伐"]);
        let formatted = format_candidates_response_str(&borrowed);
        assert_eq!(formatted, resp);

        for case in [
            "1/着/切/伐/\n".as_bytes(),
            "1/東京/\n".as_bytes(),
            b"4\n",
            "1//愛///相/\n".as_bytes(),
            "1/末尾なし".as_bytes(),
        ] {
            let collected: Vec<&str> = iter_candidates_borrowed(case).collect();
            assert_eq!(collected, parse_candidates_borrowed(case));
        }
    }

    #[test]
    fn test_parse_candidates_unpacked() {
        let resp = "1/[っ/思/]/重/御持/お持/想;注釈/\n".as_bytes();
        let unpacked = parse_candidates_unpacked(resp);
        assert_eq!(unpacked, vec!["思", "重", "御持", "お持", "想;注釈"]);

        let resp2 = "1/[ち/待/]/[っ/[つ/[て/舞/俟/\n".as_bytes();
        let unpacked2 = parse_candidates_unpacked(resp2);
        assert_eq!(unpacked2, vec!["待", "舞", "俟"]);

        let resp3 = "1/来/切/着/\n".as_bytes();
        let unpacked3 = parse_candidates_unpacked(resp3);
        assert_eq!(unpacked3, vec!["来", "切", "着"]);

        // yaskkserv2 の送りあり複数ブロック＋注釈付きレスポンスの展開
        let resp4 = "1/[れ/切/]/[る/伐;木を伐る/着/斬;人を斬る/\n".as_bytes();
        assert!(contains_okuri_bracket_block(resp4));
        assert_eq!(
            parse_candidates_unpacked_borrowed(resp4),
            vec!["切", "伐;木を伐る", "着", "斬;人を斬る"]
        );

        // 単体記号候補としての `[` / `]` は送り仮名ブロックと誤認せず保持すること
        let resp5 = "1/「/」/[/]/\n".as_bytes();
        assert!(!contains_okuri_bracket_block(resp5));
        assert_eq!(
            parse_candidates_unpacked_borrowed(resp5),
            vec!["「", "」", "[", "]"]
        );
    }

    #[test]
    fn test_euc_jp_kanji_colliding_with_2byte_utf8() {
        // EUC-JP の「的」(0xC5 0xAA), 「綻」(0xC3 0xBE) 等は
        // 2 バイト UTF-8 (U+016A 'Ū', U+00FE 'þ') として std::str::from_utf8 を通過してしまうが、
        // response_euc_to_utf8 / decode_euc_or_utf8 で正しく漢字へデコードされること。
        let teki_euc = b"1/\xc5\xaa/\n";
        assert_eq!(
            String::from_utf8(response_euc_to_utf8(teki_euc)).unwrap(),
            "1/的/\n"
        );

        let tan_euc = b"1/\xc3\xbe/\n";
        assert_eq!(
            String::from_utf8(response_euc_to_utf8(tan_euc)).unwrap(),
            "1/綻/\n"
        );

        assert_eq!(decode_euc_or_utf8(&encode_euc_jp("的")), "的");
        assert_eq!(decode_euc_or_utf8(&encode_euc_jp("綻")), "綻");
        assert_eq!(decode_euc_or_utf8(&encode_euc_jp("比")), "比");
    }

    #[test]
    fn test_decode_euc_unescapes_yaskkserv2_utf8_hex() {
        // EUC-JP 本文（「日本」「二本」）と yaskkserv2 独自の `&#x<UTF-8バイト列hex>` が混在する場合に両方正しく復元されること
        let mut mixed = b"1/".to_vec();
        mixed.extend_from_slice(&encode_euc_jp("日本"));
        mixed.extend_from_slice(b"/");
        mixed.extend_from_slice(&encode_euc_jp("二本"));
        mixed.extend_from_slice(b"/&#xf09f97be/&#xf09f87af&#xf09f87b5/\n");

        assert_eq!(
            String::from_utf8(decode_euc_response_to_utf8(&mixed)).unwrap(),
            "1/日本/二本/🗾/🇯🇵/\n"
        );
        assert_eq!(
            String::from_utf8(response_euc_to_utf8(&mixed)).unwrap(),
            "1/日本/二本/🗾/🇯🇵/\n"
        );

        // 全体が純 ASCII（is_ascii() == true）のレスポンス内にある 2/3/4 バイト UTF-8 エスケープも復元されること
        let ascii_only = b"1/&#xe29da4/0&#xe283a3/&#xc3a9/\n";
        assert_eq!(
            String::from_utf8(decode_euc_response_to_utf8(ascii_only)).unwrap(),
            "1/❤/0⃣/é/\n"
        );
        assert_eq!(
            String::from_utf8(response_euc_to_utf8(ascii_only)).unwrap(),
            "1/❤/0⃣/é/\n"
        );

        // 境界ケースと非対象パターン保護:
        // - 後続文字が直結していても 4 バイト分（8 hex 桁）のみ復元する
        // - 末尾 `;` が付く通常 HTML 数値参照（`&#xe29da4;`, `&#x1f5fe;`）は破壊しない
        // - EUC 3 バイト先頭（`0x8F`）、不正 hex、Lisp 式（`(concat "&excl\073")`）はそのまま維持する
        let preserved =
            b"1/&#xf09f97beabc/&#xe29da4;/&#x1f5fe;/&#x8feac3/(concat \"&excl\\073\")/\n";
        assert_eq!(
            String::from_utf8(decode_euc_response_to_utf8(preserved)).unwrap(),
            "1/🗾abc/&#xe29da4;/&#x1f5fe;/&#x8feac3/(concat \"&excl\\073\")/\n"
        );

        // スクラッチ再利用デコードが純 ASCII (4\n) をゼロコピーで返し、EUC-JP + &#x でも完全一致すること
        let mut scratch = String::new();
        let miss = b"4\n";
        let miss_out = decode_euc_response_to_utf8_scratch(miss, &mut scratch);
        assert_eq!(miss_out, b"4\n");
        assert_eq!(
            miss_out.as_ptr(),
            miss.as_ptr(),
            "ASCII 4\\n must borrow input slice without touching scratch"
        );
        assert_eq!(scratch.capacity(), 0);

        let mixed_out = decode_euc_response_to_utf8_scratch(&mixed, &mut scratch);
        assert_eq!(
            std::str::from_utf8(mixed_out).unwrap(),
            "1/日本/二本/🗾/🇯🇵/\n"
        );
        let retained_cap = scratch.capacity();
        let teki_euc = b"1/\xc5\xaa/"; // 末尾改行なしでも補完されること
        let teki_out = decode_euc_response_to_utf8_scratch(teki_euc, &mut scratch);
        assert_eq!(std::str::from_utf8(teki_out).unwrap(), "1/的/\n");
        assert_eq!(scratch.capacity(), retained_cap);
    }
}
