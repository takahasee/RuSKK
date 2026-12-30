use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::cache::{FxBuildHasher, FxHashMap, FxHashSet};

#[inline]
fn next_predictor_generation() -> u64 {
    static NEXT_GEN: AtomicU64 = AtomicU64::new(1);
    NEXT_GEN.fetch_add(1, Ordering::Relaxed)
}

/// 見出し語補完（`Request::Completion` / opcode 4）用の事前構築インデックス。
/// `frequencies`（個人の変換履歴）および `context_frequencies`（文脈共起プリセット・手動登録語）から
/// ロード・リロード時にメモリ上で自動構築される。
#[derive(Debug, Default, Clone)]
pub struct CompletionIndex {
    /// 送りなし見出し語（平仮名） → 基礎優先スコア
    pub midashi_scores: FxHashMap<String, u64>,
    /// `midashi_scores` のキーを UTF-8 辞書順でソートした前方一致二分探索用リスト
    pub sorted_midashi: Vec<String>,
    /// 直前確定文脈語（表記・用言・語幹） → (関連見出し語 → 文脈共起ボーナス)
    pub context_to_midashi: FxHashMap<String, FxHashMap<String, u64>>,
}

/// 読み取り専用の頻度・文脈データに基づいて候補を並び替える。
/// skkserv プロトコルではユーザーの選択を知る手段がないため、自動学習は行わない。
/// ユーザーが `~/.ruskkserv-frequency.json` を手動で編集し、seed データを投入する。
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct FrequencyPredictor {
    /// 見出し語 → (候補 → 出現回数) のマッピング
    pub frequencies: FxHashMap<String, FxHashMap<String, u64>>,
    /// 文脈語（漢字/単語） → (候補 → 共起回数) のマッピング
    #[serde(default)]
    pub context_frequencies: FxHashMap<String, FxHashMap<String, u64>>,
    #[serde(skip)]
    pub storage_path: Option<PathBuf>,
    #[serde(skip)]
    pub completion_index: CompletionIndex,
    #[serde(skip)]
    pub generation: u64,
}

impl FrequencyPredictor {
    pub fn new(storage_path: Option<PathBuf>) -> Self {
        let mut predictor = Self {
            frequencies: FxHashMap::default(),
            context_frequencies: FxHashMap::default(),
            storage_path: None,
            completion_index: CompletionIndex::default(),
            generation: next_predictor_generation(),
        };
        if let Some(ref path) = storage_path
            && let Err(err) = predictor.load(path)
        {
            if path.exists() {
                tracing::warn!(error = %err, path = ?path, "existing frequency data file failed to load (syntax error?) — starting fresh without modifying file");
            } else {
                debug!(error = %err, "no existing frequency data loaded, starting fresh");
            }
        }
        predictor.storage_path = storage_path;
        predictor
    }

    /// 起動・リロード用: `storage_path` から生データを読み込み、有効な `context_frequencies` が空の場合は
    /// 組み込みデフォルトプリセットを適用した上で、`expand_aliases()`（および補完インデックス構築）を 1 回だけ実行する。
    /// 戻り値の `bool` は組み込みデフォルトプリセットが適用されたかどうかを示す。
    pub fn load_with_default_presets(storage_path: Option<PathBuf>) -> anyhow::Result<(Self, bool)> {
        let mut predictor = Self::new_unloaded(storage_path.clone());
        if let Some(ref path) = storage_path
            && let Some(bytes) = read_seed_file_nofollow_if_exists(path, MAX_DICT_FILE_BYTES)?
        {
            let data = String::from_utf8(bytes)?;
            let loaded: FrequencyPredictor = serde_json::from_str(&data)?;
            predictor.frequencies = loaded.frequencies;
            predictor.context_frequencies = loaded.context_frequencies;
        }
        let has_valid_context = predictor
            .context_frequencies
            .values()
            .any(|m| m.values().any(|&v| v > 0));
        let used_presets = if !has_valid_context {
            predictor.context_frequencies.clear();
            predictor.merge_default_presets_raw()?;
            true
        } else {
            false
        };
        predictor.expand_aliases();
        Ok((predictor, used_presets))
    }

    /// ファイル読み込みやエイリアス展開を行わずに、保存先パスだけを設定した空のインスタンスを生成する。
    /// `init-seed` や `import-user-dict` など、直後に生データ読込・上書きを行う CLI サブコマンド用。
    pub fn new_unloaded(storage_path: Option<PathBuf>) -> Self {
        Self {
            frequencies: FxHashMap::default(),
            context_frequencies: FxHashMap::default(),
            storage_path,
            completion_index: CompletionIndex::default(),
            generation: next_predictor_generation(),
        }
    }

    pub fn load<P: AsRef<Path>>(&mut self, path: P) -> anyhow::Result<()> {
        let path = path.as_ref();
        let Some(bytes) = read_seed_file_nofollow_if_exists(path, MAX_DICT_FILE_BYTES)? else {
            return Ok(());
        };
        let data = String::from_utf8(bytes)?;
        let loaded: FrequencyPredictor = serde_json::from_str(&data)?;
        self.frequencies = loaded.frequencies;
        self.context_frequencies = loaded.context_frequencies;
        self.expand_aliases();
        Ok(())
    }

    /// 永続化ファイルが存在し非空の場合、エイリアス展開前の生データを再読み込みする。
    /// ファイル保存時（init-seed / import-user-dict）にランタイム用のエイリアスが書き出されるのを防ぐ。
    /// ファイルが存在するのに構文エラーまたはシンボリックリンクがある場合は、誤上書き・TCC 悪用を防ぐためエラーを返す。
    fn reload_raw_if_exists(&mut self) -> anyhow::Result<()> {
        if let Some(ref path) = self.storage_path
            && let Some(bytes) = read_seed_file_nofollow_if_exists(path, MAX_DICT_FILE_BYTES)?
        {
            let data = String::from_utf8(bytes)?;
            if !data.trim().is_empty() {
                let loaded: FrequencyPredictor = serde_json::from_str(&data)?;
                self.frequencies = loaded.frequencies;
                self.context_frequencies = loaded.context_frequencies;
            }
        }
        Ok(())
    }

    pub fn save(&self) -> anyhow::Result<()> {
        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

        if let Some(ref path) = self.storage_path {
            match fs::symlink_metadata(path) {
                Ok(sym_meta) => {
                    if sym_meta.file_type().is_symlink() {
                        anyhow::bail!(
                            "refusing to overwrite symlink seed path: {}",
                            path.display()
                        );
                    }
                    if !sym_meta.file_type().is_file() {
                        anyhow::bail!(
                            "target seed path is not a regular file: {}",
                            path.display()
                        );
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            let parent = match path.parent() {
                Some(p) if !p.as_os_str().is_empty() => p,
                _ => Path::new("."),
            };
            fs::create_dir_all(parent)?;

            let file_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("ruskkserv-frequency.json");
            let pid = std::process::id();
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_path = parent.join(format!(".{file_name}.tmp.{pid}.{seq}"));

            let mut opts = fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }

            let write_result = (|| -> anyhow::Result<()> {
                let file = opts.open(&tmp_path)?;
                let mut writer = BufWriter::with_capacity(32 * 1024, file);
                serde_json::to_writer_pretty(&mut writer, &self)?;
                writer.flush()?;
                let file = writer
                    .into_inner()
                    .map_err(|e| anyhow::anyhow!("flush failed: {}", e.error()))?;
                file.sync_all()?;
                Ok(())
            })();

            if let Err(err) = write_result {
                let _ = fs::remove_file(&tmp_path);
                return Err(err);
            }

            if let Err(err) = fs::rename(&tmp_path, path) {
                let _ = fs::remove_file(&tmp_path);
                return Err(err.into());
            }
        }
        Ok(())
    }

    pub const DEFAULT_SEED_JSON: &'static str = include_str!("../data/default-seed.json");

    /// 組み込みのデフォルト文脈プリセットをパースして返す。
    pub fn default_preset_data() -> anyhow::Result<FrequencyPredictor> {
        let data: FrequencyPredictor = serde_json::from_str(Self::DEFAULT_SEED_JSON)?;
        Ok(data)
    }

    /// エイリアス展開を行わずにデフォルト文脈プリセットの生データのみをマージする。
    fn merge_default_presets_raw(&mut self) -> anyhow::Result<()> {
        let preset = Self::default_preset_data()?;
        for (ctx, cands) in preset.context_frequencies {
            let entry = self.context_frequencies.entry(ctx).or_default();
            for (cand, count) in cands {
                let current = entry.entry(cand).or_insert(0);
                *current = (*current).max(count);
            }
        }
        Ok(())
    }

    /// 組み込みのデフォルト文脈プリセット（context_frequencies）をマージする。
    /// 既存の frequencies や context_frequencies は維持され、プリセット側の値が追加・更新（最大値）される。
    pub fn merge_default_presets(&mut self) -> anyhow::Result<()> {
        self.merge_default_presets_raw()?;
        self.expand_aliases();
        Ok(())
    }

    /// context_frequencies に正のスコアを持つ有効な文脈ルールが存在しない場合
    /// （seed ファイルが存在しない・空マップや 0 のみなど）に、
    /// 組み込みプリセットをメモリ上で適用する（ファイルには書き込まない）。
    /// 適用した場合は true を返す。
    pub fn ensure_default_context_presets(&mut self) -> bool {
        if self
            .context_frequencies
            .values()
            .any(|m| m.values().any(|&v| v > 0))
        {
            return false;
        }
        self.context_frequencies.clear();
        self.merge_default_presets().is_ok()
    }

    /// seed ファイル（~/.ruskkserv-frequency.json）を初期化またはマージして保存のみ行う（CLI サブコマンド向け）。
    /// 直後にプロセス終了する場合にランタイム用の補完インデックス構築 FFI を省略する。
    pub fn init_seed_file_only(&mut self, force: bool) -> anyhow::Result<()> {
        if force {
            let preset = Self::default_preset_data()?;
            self.frequencies = preset.frequencies;
            self.context_frequencies = preset.context_frequencies;
        } else {
            self.reload_raw_if_exists()?;
            self.merge_default_presets_raw()?;
        }
        self.save()
    }

    /// seed ファイル（~/.ruskkserv-frequency.json）を初期化またはマージして保存し、メモリ上のエイリアスも展開する。
    /// force が true の場合はプリセットで完全上書きし、false の場合は既存データを保持したままマージする。
    pub fn init_seed(&mut self, force: bool) -> anyhow::Result<()> {
        self.init_seed_file_only(force)?;
        self.expand_aliases();
        Ok(())
    }

    /// macSKK などのユーザー辞書 (skk-jisyo.utf8) をパースして frequencies を更新し、
    /// ファイルへの保存のみを行う（CLI サブコマンド向け・補完インデックス再構築を省略）。
    pub fn import_from_skk_dict_file_only<P: AsRef<Path>>(
        &mut self,
        dict_path: P,
    ) -> anyhow::Result<()> {
        let _ = self.import_from_skk_dict_inner(dict_path, false)?;
        Ok(())
    }

    /// macSKK などのユーザー辞書 (skk-jisyo.utf8) をパースし、
    /// 既存の seed ファイル（`frequencies` / `context_frequencies`）から差分がある場合のみ保存する。
    /// ファイルが存在しない場合は初回作成として保存し `Ok(true)` を返す。
    pub fn import_from_skk_dict_if_changed<P: AsRef<Path>>(
        &mut self,
        dict_path: P,
    ) -> anyhow::Result<bool> {
        self.import_from_skk_dict_inner(dict_path, true)
    }

    fn import_from_skk_dict_inner<P: AsRef<Path>>(
        &mut self,
        dict_path: P,
        only_save_if_changed: bool,
    ) -> anyhow::Result<bool> {
        let bytes = read_file_with_limit(dict_path.as_ref(), MAX_DICT_FILE_BYTES)?;
        let content = String::from_utf8(bytes)?;
        self.reload_raw_if_exists()?;
        let file_existed = self.storage_path.as_ref().is_some_and(|p| p.exists());
        let prev_frequencies = only_save_if_changed.then(|| self.frequencies.clone());
        let prev_context = only_save_if_changed.then(|| self.context_frequencies.clone());

        let mut seen_midashi: FxHashSet<String> = FxHashSet::default();
        for line in content.lines() {
            let line = line.trim();
            // コメント行や空行はスキップ
            if line.is_empty() || line.starts_with(';') {
                continue;
            }

            // フォーマット: 見出し語 /候補1/候補2/ または 見出し語 /[送り/候補1/]/
            let mut parts = line.splitn(2, ' ');
            let midashi = match parts.next() {
                Some(m) if !m.is_empty() => m,
                _ => continue,
            };

            let cands_part = match parts.next() {
                Some(c) if c.starts_with('/') && c.ends_with('/') => c,
                _ => continue,
            };

            let candidates = parse_dict_line_candidates(cands_part);
            if candidates.is_empty() {
                continue;
            }

            let is_first_in_file = !seen_midashi.contains(midashi);
            if is_first_in_file {
                seen_midashi.insert(midashi.to_string());
            }
            let entry = match self.frequencies.get_mut(midashi) {
                Some(m) => m,
                None => self.frequencies.entry(midashi.to_string()).or_default(),
            };
            if is_first_in_file {
                // 現存する見出し語は過去の max による同点潰れ・順位固定を防ぎ、最新の候補順で再構築する。
                entry.clear();
            }

            // 順番に応じてスコアを付与 (先頭ほど高い)
            // 候補がN個の場合、1番目=N点, 2番目=N-1点, ..., N番目=1点
            let total_cands = candidates.len() as u64;
            for (idx, cand_text) in candidates.into_iter().enumerate() {
                let score = total_cands.saturating_sub(idx as u64);
                let current = entry.entry(cand_text).or_insert(0);
                *current = (*current).max(score);
            }
        }

        // context_frequencies が空なら、デフォルトプリセットも一緒に初期化
        if self.context_frequencies.is_empty() {
            let _ = self.merge_default_presets_raw();
        }

        let changed = match (prev_frequencies, prev_context) {
            (Some(pf), Some(pc)) => {
                !file_existed || self.frequencies != pf || self.context_frequencies != pc
            }
            _ => true,
        };

        // エイリアス展開前のクリーンなデータを保存する（差分なし＋スキップ指定時は保存しない）
        if !only_save_if_changed || changed {
            self.save()?;
        }
        Ok(changed)
    }

    /// macSKK などのユーザー辞書 (skk-jisyo.utf8) をパースし、
    /// 候補の順番に応じたスコアを frequencies にインポートする。
    /// 辞書に現存する見出し語は最新の候補順（N, N-1, ..., 1）で上書き再構築して同点潰れを防ぎ、
    /// 辞書に現れない（ユーザー辞書から削除済みの）見出し語の履歴は保持する。
    /// 送りありブロック（例: `きr /[る/着/切/伐/]/[り/切/]/`）も正確にパースし、
    /// `"[る"` や `"]"` などの不要記号の混入を完全に防止する。
    /// context_frequencies が空の場合はデフォルトプリセットも自動注入する。
    pub fn import_from_skk_dict<P: AsRef<Path>>(&mut self, dict_path: P) -> anyhow::Result<()> {
        self.import_from_skk_dict_file_only(dict_path)?;
        self.expand_aliases();
        Ok(())
    }

    /// 指定した直前確定単語 `ctx` に対して有効な文脈共起ルールが存在する場合、
    /// マッチした正規化文脈キー（完全一致 $O(1)$、または形態素解析による右主辞キー）を返す。
    /// 例: `"服"` -> `Some("服")`, `"鶏むね肉"` -> `Some("肉")`, `"腕時計"` -> `Some("時計")`, `"皮肉"` -> `None`
    pub fn resolve_context_key<'a>(&'a self, ctx: &str) -> Option<&'a str> {
        if self.context_frequencies.is_empty() || ctx.is_empty() {
            return None;
        }
        if let Some((k, m)) = self.context_frequencies.get_key_value(ctx)
            && !m.is_empty()
        {
            return Some(k.as_str());
        }
        for fb in crate::system_dict::morphological_context_fallbacks(ctx).iter() {
            if let Some((k, m)) = self.context_frequencies.get_key_value(fb.as_ref())
                && !m.is_empty()
            {
                return Some(k.as_str());
            }
        }
        None
    }

    /// context_frequencies から文脈マップを取得する（空マップは None として扱う）。
    /// 完全一致を $O(1)$ で最優先し、未登録の複合語・助詞付きフレーズの場合は形態素解析の右主辞へフォールバックする。
    fn get_context_map<'a>(&'a self, ctx: &str) -> Option<&'a FxHashMap<String, u64>> {
        if self.context_frequencies.is_empty() || ctx.is_empty() {
            return None;
        }
        if let Some(m) = self.context_frequencies.get(ctx).filter(|m| !m.is_empty()) {
            return Some(m);
        }
        for fb in crate::system_dict::morphological_context_fallbacks(ctx).iter() {
            if let Some(m) = self
                .context_frequencies
                .get(fb.as_ref())
                .filter(|m| !m.is_empty())
            {
                return Some(m);
            }
        }
        None
    }

    /// 見出し語補完（opcode 4）向けに、直前確定単語 `ctx` に対応する正規化補完文脈キーを解決する。
    pub fn resolve_completion_context_key<'a>(&'a self, ctx: &str) -> Option<&'a str> {
        if self.completion_index.context_to_midashi.is_empty() || ctx.is_empty() {
            return None;
        }
        if let Some((k, m)) = self.completion_index.context_to_midashi.get_key_value(ctx)
            && !m.is_empty()
        {
            return Some(k.as_str());
        }
        for fb in crate::system_dict::morphological_context_fallbacks(ctx).iter() {
            if let Some((k, m)) = self
                .completion_index
                .context_to_midashi
                .get_key_value(fb.as_ref())
                && !m.is_empty()
            {
                return Some(k.as_str());
            }
        }
        None
    }

    fn get_completion_context_map<'a>(&'a self, ctx: &str) -> Option<&'a FxHashMap<String, u64>> {
        if self.completion_index.context_to_midashi.is_empty() || ctx.is_empty() {
            return None;
        }
        if let Some(m) = self
            .completion_index
            .context_to_midashi
            .get(ctx)
            .filter(|m| !m.is_empty())
        {
            return Some(m);
        }
        for fb in crate::system_dict::morphological_context_fallbacks(ctx).iter() {
            if let Some(m) = self
                .completion_index
                .context_to_midashi
                .get(fb.as_ref())
                .filter(|m| !m.is_empty())
            {
                return Some(m);
            }
        }
        None
    }

    /// 指定した直前確定単語 `ctx` に対する文脈共起ルールが存在するか返す。
    #[inline]
    pub fn has_context_rules(&self, ctx: &str) -> bool {
        self.get_context_map(ctx).is_some()
    }

    /// 指定された文脈語 `ctx` の共起ルールに、候補イテレータ内のいずれかの候補が一致するか判定する（ゼロアロケーション）。
    #[inline]
    pub fn any_candidate_matches_context<'a, I>(&self, ctx: &str, candidates: I) -> bool
    where
        I: IntoIterator<Item = &'a str>,
    {
        let Some(ctx_map) = self.get_context_map(ctx) else {
            return false;
        };
        candidates
            .into_iter()
            .any(|cand| get_score(ctx_map, clean_candidate(cand)) > 0)
    }

    /// frequencies から見出し語マップを取得する（空マップは None として扱う）。
    /// ASCII 大文字を含む場合（例: "てだR"）は小文字化（"てだr"）でも検索を試行する。
    fn get_freq_map<'a>(&'a self, midashi: &str) -> Option<&'a FxHashMap<String, u64>> {
        if let Some(map) = self.frequencies.get(midashi).filter(|m| !m.is_empty()) {
            return Some(map);
        }
        if midashi.bytes().any(|b| b.is_ascii_uppercase()) {
            let lower = midashi.to_ascii_lowercase();
            return self.frequencies.get(&lower).filter(|m| !m.is_empty());
        }
        None
    }

    /// 見出し語または現在の文脈に対して、並び替えルールが存在するかを超高速判定する。
    /// これが false の場合、候補のパースや並び替え処理を一切行わずに直結バイパス（完全ゼロコピー）できる。
    pub fn should_rank<S: AsRef<str>>(&self, context: &[S], midashi: &str) -> bool {
        if self
            .get_freq_map(midashi)
            .map(|m| !m.is_empty())
            .unwrap_or(false)
        {
            return true;
        }
        if !context.is_empty() && !self.context_frequencies.is_empty() {
            for ctx in context {
                if self.get_context_map(ctx.as_ref()).is_some() {
                    return true;
                }
            }
        }
        false
    }

    /// 見出し語に対する frequencies の最高スコア候補が、現在の候補群に含まれていないか判定する。
    /// Primary (azooKey) に存在せず Fallback (yaskkserv2) 側にのみ存在するユーザー辞書語（例: "みぎや" -> "→"）を
    /// 補完マージすべきかどうかの判定に使用する。
    pub fn is_top_freq_candidate_missing(&self, midashi: &str, candidates: &[&str]) -> bool {
        let Some(freq_map) = self.get_freq_map(midashi) else {
            return false;
        };
        let Some(&max_score) = freq_map.values().max() else {
            return false;
        };
        if max_score == 0 {
            return false;
        }
        let best_in_cands = candidates
            .iter()
            .map(|&c| get_score(freq_map, clean_candidate(c)))
            .max()
            .unwrap_or(0);
        best_in_cands < max_score
    }

    /// 借用スライス (&str) を対象に、アロケーションなしで候補を並び替える。
    /// 優先階層は `文脈共起スコア > 個人頻度 (frequencies) > システム辞書/注釈・形状ボーナス > 元の候補順`。
    /// annotation_priority が true の場合、macOS システム辞書（大辞林等）の掲載語
    /// または SKK 注釈付き単語にボーナススコア（100点）を加算し、さらに送りなし見出しでは
    /// 送り仮名・助詞が混入していない純粋な送りなし候補に形状ボーナス（20点）を加算する。
    pub fn rank_candidates_borrowed<'a, S: AsRef<str>>(
        &self,
        context: &[S],
        midashi: &str,
        candidates: &[&'a str],
        annotation_priority: bool,
    ) -> Vec<&'a str> {
        self.rank_candidates_borrowed_with_deadline(
            context,
            midashi,
            candidates,
            annotation_priority,
            None,
        )
        .0
    }

    /// `ffi_deadline` を上限として未キャッシュ時のシステム辞書 FFI 照会を制御しながら候補を並び替える。
    /// 予算超過により未照会のままスキップされた上位候補（`idx < 12`）のスライスも併せて返す。
    pub fn rank_candidates_borrowed_with_deadline<'a, S: AsRef<str>>(
        &self,
        context: &[S],
        midashi: &str,
        candidates: &[&'a str],
        annotation_priority: bool,
        ffi_deadline: Option<std::time::Instant>,
    ) -> (Vec<&'a str>, Vec<&'a str>) {
        let (ranked, skipped_cold, _) = self.rank_candidates_borrowed_detailed(
            context,
            midashi,
            candidates,
            annotation_priority,
            ffi_deadline,
        );
        (ranked, skipped_cold)
    }

    /// `ffi_deadline` を上限としてシステム辞書 FFI 照会を制御しながら候補を並び替え、
    /// `(整列済み候補, コールドスキップ候補, 文脈スコアが1件以上一致したか)` を返す。
    pub fn rank_candidates_borrowed_detailed<'a, S: AsRef<str>>(
        &self,
        context: &[S],
        midashi: &str,
        candidates: &[&'a str],
        annotation_priority: bool,
        ffi_deadline: Option<std::time::Instant>,
    ) -> (Vec<&'a str>, Vec<&'a str>, bool) {
        let (reordered_opt, skipped_cold, context_matched) = self.rank_candidates_borrowed_cow(
            context,
            midashi,
            candidates,
            annotation_priority,
            ffi_deadline,
        );
        (
            reordered_opt.unwrap_or_else(|| candidates.to_vec()),
            skipped_cold,
            context_matched,
        )
    }

    /// 候補順が変化した場合のみ `Some(ranked_vec)` を返し、元の順序が既に最適（広義単調減少・全同点・対象外）
    /// である場合は `None` を返してソートおよび `Vec` 再確保を完全にスキップする内部高速版。
    pub(crate) fn rank_candidates_borrowed_cow<'a, S: AsRef<str>>(
        &self,
        context: &[S],
        midashi: &str,
        candidates: &[&'a str],
        annotation_priority: bool,
        ffi_deadline: Option<std::time::Instant>,
    ) -> (Option<Vec<&'a str>>, Vec<&'a str>, bool) {
        if candidates.len() <= 1 {
            return (None, Vec::new(), false);
        }

        let freq_map = self.get_freq_map(midashi);
        let has_freq = freq_map.map(|m| !m.is_empty()).unwrap_or(false);

        // 文脈マップの取得: RuSKKserv の文脈は通常直前の確定単語1語（要素数 0 または 1）
        // 大半のケースで中間 Vec を作らずゼロアロケーションで処理する
        let single_ctx_map = if context.len() == 1 && !self.context_frequencies.is_empty() {
            self.get_context_map(context[0].as_ref())
        } else {
            None
        };
        let multi_ctx_maps: Vec<&FxHashMap<String, u64>> =
            if context.len() > 1 && !self.context_frequencies.is_empty() {
                context
                    .iter()
                    .filter_map(|ctx| self.get_context_map(ctx.as_ref()))
                    .collect()
            } else {
                Vec::new()
            };

        let has_context = single_ctx_map.is_some() || !multi_ctx_maps.is_empty();
        let is_affix = !matches!(
            crate::okuri::classify_midashi(midashi),
            crate::okuri::MidashiKind::Normal(_)
        );
        let effective_annotation_priority = annotation_priority && !is_affix;
        if !has_freq && !has_context && !effective_annotation_priority {
            return (None, Vec::new(), false);
        }

        const ANNOTATION_BONUS: u64 = 100;
        const OKURI_NASHI_CLEAN_BONUS: u64 = 20;

        let parsed_okuri = if effective_annotation_priority {
            crate::okuri::parse_okuri_midashi_extended(midashi)
        } else {
            None
        };
        let is_okuri = parsed_okuri.is_some();

        let mut skipped_cold: Vec<&'a str> = Vec::new();
        // (元インデックス, 候補文字列, (文脈共起スコア, 個人頻度スコア, システム辞書/注釈・形状スコア))
        // 優先階層を厳密に「文脈一致 > ユーザー辞書・個人頻度 > システム辞書・注釈 > 元順」とすることで、
        // 非文脈時はユーザー辞書順が注釈ボーナスに逆転されず、文脈一致時は必ず文脈候補が先頭になる。
        let mut indexed_cands: Vec<(usize, &'a str, (u64, u64, u64))> =
            Vec::with_capacity(candidates.len());
        let mut context_matched = false;
        let mut prev_score = (u64::MAX, u64::MAX, u64::MAX);
        let mut needs_sort = false;

        for (idx, &cand) in candidates.iter().enumerate() {
            let clean = clean_candidate(cand);
            let global_count = freq_map.map(|m| get_score(m, clean)).unwrap_or(0);
            let context_score: u64 = if let Some(m) = single_ctx_map {
                get_score(m, clean)
            } else if !multi_ctx_maps.is_empty() {
                multi_ctx_maps
                    .iter()
                    .map(|m| get_score(m, clean))
                    .fold(0u64, u64::saturating_add)
            } else {
                0
            };
            if context_score > 0 {
                context_matched = true;
            }

            let annotation_score: u64 = if effective_annotation_priority {
                // 上位12件かつ ffi_deadline 内のみ未キャッシュ時のシステム辞書 FFI 照会を許可し、
                // 13件目以降または予算超過時はキャッシュヒットのみ採用して応答タイムアウトを防止する
                let within_index_cap = idx < 12;
                let (in_dict, cold_skipped) =
                    crate::system_dict::is_annotated_or_in_dict_parsed_budgeted(
                        cand,
                        parsed_okuri.as_ref(),
                        within_index_cap,
                        ffi_deadline,
                    );
                if within_index_cap && cold_skipped {
                    skipped_cold.push(cand);
                }
                let dict_bonus = if in_dict { ANNOTATION_BONUS } else { 0 };
                let shape_bonus = if !is_okuri && has_clean_okuri_nashi_shape(clean) {
                    OKURI_NASHI_CLEAN_BONUS
                } else {
                    0
                };
                dict_bonus.saturating_add(shape_bonus)
            } else {
                0
            };

            let score = (context_score, global_count, annotation_score);
            if score > prev_score {
                needs_sort = true;
            }
            prev_score = score;
            indexed_cands.push((idx, cand, score));
        }

        // 全候補が既にスコア降順（広義単調減少・全同点を含む）であればソートおよび再確保を完全スキップ
        if !needs_sort {
            return (None, skipped_cold, context_matched);
        }

        indexed_cands.sort_unstable_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));

        (
            Some(indexed_cands.into_iter().map(|(_, cand, _)| cand).collect()),
            skipped_cold,
            context_matched,
        )
    }

    /// seed ロード時に frequencies / context_frequencies の各マップに対して、
    /// スコア 0 エントリおよび空マップを正規化除去したうえで、
    /// 送りあり変換の語幹と終止形を繋ぐエイリアス（「切 ↔ 切る」「確認 ↔ 確認する」等）のみを展開する。
    /// 漢字熟語やカタカナ語の途中を切るような接頭辞部分文字列（例: 「漁港 → 漁」「時間 → 時」「包丁 → 包」）は
    /// 通常の変換と接頭語が混同される原因となるため一切生成しない。
    /// これによりランタイムのスコア照合が HashMap::get の O(1) のみで完結する。
    /// あわせて見出し語補完（opcode 4）用のインデックスも再構築する。
    pub fn expand_aliases(&mut self) {
        prune_zero_and_empty_maps(&mut self.frequencies);
        prune_zero_and_empty_maps(&mut self.context_frequencies);
        expand_map_aliases(&mut self.frequencies);
        expand_context_map_aliases(&mut self.context_frequencies);
        self.rebuild_completion_index();
        self.generation = next_predictor_generation();
    }

    /// `frequencies` および `context_frequencies`（文脈共起プリセット・手動登録語）から、
    /// 見出し語補完（`Request::Completion` / opcode 4）用の高速インデックスを構築する。
    pub fn rebuild_completion_index(&mut self) {
        let mut midashi_scores: FxHashMap<String, u64> = FxHashMap::default();
        let mut context_to_midashi: FxHashMap<String, FxHashMap<String, u64>> =
            FxHashMap::default();
        // 候補表記 -> (最も優先度の高い送りなし見出し語, スコア)
        let mut word_to_reading: FxHashMap<String, (String, u64)> = FxHashMap::default();

        // 1. frequencies から送りなし見出し語スコアと (表記 -> 見出し語) 逆引きマップを構築
        for (midashi, cand_map) in &self.frequencies {
            if !is_completion_target_midashi(midashi) {
                continue;
            }
            let total_score = cand_map
                .values()
                .copied()
                .fold(0u64, u64::saturating_add);
            if total_score == 0 {
                continue;
            }
            let base = 100u64.saturating_add(total_score.min(500));
            let entry = midashi_scores.entry(midashi.clone()).or_insert(0);
            *entry = (*entry).max(base);

            for (cand, &sc) in cand_map {
                let clean = clean_candidate(cand);
                if clean.is_empty() || is_unverified_okuri_fragment(clean) {
                    continue;
                }
                let replace = match word_to_reading.get(clean) {
                    None => true,
                    Some((prev_m, prev_sc)) => {
                        sc > *prev_sc
                            || (sc == *prev_sc
                                && (midashi.chars().count() < prev_m.chars().count()
                                    || (midashi.chars().count() == prev_m.chars().count()
                                        && midashi < prev_m)))
                    }
                };
                if replace {
                    word_to_reading.insert(clean.to_string(), (midashi.clone(), sc));
                }
            }
        }

        // 単語表記から送りなし平仮名見出し語を解決するクロージャ（逆引き -> システム形態素解析/純カナ変換）
        let resolve_reading = |word: &str| -> Option<String> {
            if let Some((m, _)) = word_to_reading.get(word) {
                return Some(m.clone());
            }
            crate::system_dict::infer_hiragana_reading(word)
                .filter(|r| is_completion_target_midashi(r))
        };

        // 2. context_frequencies から文脈名詞・ターゲットの読みを解決し、
        //    基礎スコア・順方向連想・逆方向連想・同一ターゲット共有クラスタを構築
        //    target_clusters: ターゲット語 -> Vec<(文脈語, 文脈語の読み[2文字以上のみSome], スコア)>
        let mut target_clusters: FxHashMap<String, Vec<(String, Option<String>, u64)>> =
            FxHashMap::default();

        for (ctx_word, targets_map) in &self.context_frequencies {
            if targets_map.is_empty() {
                continue;
            }
            let ctx_reading = resolve_reading(ctx_word);
            let max_ctx_score = targets_map.values().copied().max().unwrap_or(0);

            if let Some(ref c_read) = ctx_reading {
                // スコア 10 の手動アンカーでは 70 点（基礎補完スコア）となる
                let ctx_base = 50u64.saturating_add(max_ctx_score.min(20).saturating_mul(2));
                let entry = midashi_scores.entry(c_read.clone()).or_insert(0);
                *entry = (*entry).max(ctx_base);
            }

            for (target_word, &score) in targets_map {
                if score == 0 {
                    continue;
                }
                // (a) ターゲット側が送りなし名詞・サ変語幹（例: "事項", "包丁", "確認"）の場合:
                //     基礎補完スコアへの登録 ＋ 順方向文脈連想 (ctx_word -> target_reading)
                if let Some(t_read) = resolve_reading(target_word) {
                    let t_base = 50u64.saturating_add(score.min(20).saturating_mul(2));
                    let entry = midashi_scores.entry(t_read.clone()).or_insert(0);
                    *entry = (*entry).max(t_base);

                    if ctx_reading.as_deref() != Some(t_read.as_str()) {
                        let inner = context_to_midashi.entry(ctx_word.clone()).or_default();
                        if let Some(cur) = inner.get_mut(t_read.as_str()) {
                            *cur = (*cur).max(score.saturating_mul(10));
                        } else {
                            inner.insert(t_read, score.saturating_mul(10));
                        }
                    }
                }

                // (b) 逆方向文脈連想 (target_word -> ctx_reading)
                if let Some(ref c_read) = ctx_reading {
                    let inner = context_to_midashi.entry(target_word.clone()).or_default();
                    if let Some(cur) = inner.get_mut(c_read.as_str()) {
                        *cur = (*cur).max(score.saturating_mul(6));
                    } else {
                        inner.insert(c_read.clone(), score.saturating_mul(6));
                    }
                }

                // (c) クラスタ連想は終止形ターゲット（末尾が平仮名の用言）を軸に束ねる。
                //     1 文字文脈語（「木」「服」「肉」「家」等、ctx_reading == None）も発火元として含める。
                if target_word
                    .chars()
                    .last()
                    .is_some_and(is_hiragana_char)
                {
                    target_clusters.entry(target_word.clone()).or_default().push((
                        ctx_word.clone(),
                        ctx_reading.clone(),
                        score,
                    ));
                }
            }
        }

        // 3. 同一ターゲットを共有する文脈名詞クラスタ間の連想（例: "病院" <-> "症状" via "診る"、"木" -> "森林" via "伐る"）
        const MAX_CLUSTER_MEMBERS: usize = 64;
        for members in target_clusters.values_mut() {
            if members.len() < 2 {
                continue;
            }
            members.sort_unstable_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
            members.truncate(MAX_CLUSTER_MEMBERS);

            for i in 0..members.len() {
                let mut inner_opt: Option<&mut FxHashMap<String, u64>> = None;
                for j in 0..members.len() {
                    if i == j || members[i].0 == members[j].0 {
                        continue;
                    }
                    let Some(ref reading_b) = members[j].1 else {
                        continue;
                    };
                    if members[i].1.as_deref() == Some(reading_b.as_str()) {
                        continue;
                    }
                    let co_score = members[i].2.min(members[j].2).saturating_mul(4);
                    let inner = match inner_opt.as_mut() {
                        Some(m) => &mut **m,
                        None => {
                            inner_opt = Some(
                                context_to_midashi
                                    .entry(members[i].0.clone())
                                    .or_default(),
                            );
                            inner_opt.as_deref_mut().unwrap()
                        }
                    };
                    if let Some(cur) = inner.get_mut(reading_b.as_str()) {
                        *cur = (*cur).max(co_score);
                    } else {
                        inner.insert(reading_b.clone(), co_score);
                    }
                }
            }
        }

        let mut sorted_midashi: Vec<String> = midashi_scores.keys().cloned().collect();
        sorted_midashi.sort_unstable();

        self.completion_index = CompletionIndex {
            midashi_scores,
            sorted_midashi,
            context_to_midashi,
        };
    }

    /// 見出し語補完（`Request::Completion` / opcode 4）のバックエンド応答候補 `upstream_cands` に対し、
    /// `frequencies`（個人頻度）および `context_frequencies`（文脈共起プリセット・手動登録語・直前文脈連想）を用いて
    /// 重要見出し語の先頭注入（`yaskkserv2` の辞書順 64 件上限からの脱落救済）および優先ソートを行う。
    ///
    /// 補完インデックス内に `prefix` と前方一致する見出し語が 1 件も存在しない場合は `None` を返し、
    /// 呼び出し側でバックエンドの元レスポンスをゼロコピーのまま返却できるようにする。
    pub fn complete_and_rank_midashi<'a, S: AsRef<str>>(
        &'a self,
        context: &[S],
        prefix: &str,
        upstream_cands: &[&'a str],
        context_ranking: bool,
    ) -> Option<Vec<&'a str>> {
        if prefix.is_empty()
            || upstream_cands.is_empty()
            || !matches!(
                crate::okuri::classify_midashi(prefix),
                crate::okuri::MidashiKind::Normal(_)
            )
        {
            return None;
        }
        if self.completion_index.midashi_scores.is_empty()
            && self.completion_index.context_to_midashi.is_empty()
        {
            return None;
        }

        let single_ctx_map = if context_ranking && context.len() == 1 {
            self.get_completion_context_map(context[0].as_ref())
        } else {
            None
        };
        let multi_ctx_maps: Vec<&FxHashMap<String, u64>> =
            if context_ranking && context.len() > 1 {
                context
                    .iter()
                    .filter_map(|c| self.get_completion_context_map(c.as_ref()))
                    .collect()
            } else {
                Vec::new()
            };

        let score_for_midashi = |m: &str| -> u64 {
            if m == prefix || !m.starts_with(prefix) {
                return 0;
            }
            let base = self
                .completion_index
                .midashi_scores
                .get(m)
                .copied()
                .unwrap_or(0);
            let ctx_bonus: u64 = if let Some(cm) = single_ctx_map {
                cm.get(m).copied().unwrap_or(0)
            } else if !multi_ctx_maps.is_empty() {
                multi_ctx_maps
                    .iter()
                    .map(|cm| cm.get(m).copied().unwrap_or(0))
                    .fold(0u64, u64::saturating_add)
            } else {
                0
            };
            base.saturating_add(ctx_bonus.saturating_mul(10))
        };

        // 1. upstream_cands 内に存在する候補のスコアと位置を記録
        let mut upstream_set: FxHashSet<&'a str> =
            FxHashSet::with_capacity_and_hasher(upstream_cands.len(), FxBuildHasher::default());
        let mut scored_candidates: Vec<(&'a str, u64, bool, usize, usize)> = Vec::new();
        for (idx, &cand) in upstream_cands.iter().enumerate() {
            upstream_set.insert(cand);
            let sc = score_for_midashi(cand);
            if sc > 0 {
                scored_candidates.push((cand, sc, true, cand.chars().count(), idx));
            }
        }

        // 2. upstream_cands から漏れた（yaskkserv2 の 64 件上限等で脱落した）インデックス内の前方一致見出し語を収集
        //    ソート済み配列への二分探索（partition_point）により O(log M + K) で前方一致範囲のみを走査する
        let mut extra_scored: Vec<(&'a str, u64, usize)> = Vec::new();

        let start = self
            .completion_index
            .sorted_midashi
            .partition_point(|m| m.as_str() < prefix);
        for m in &self.completion_index.sorted_midashi[start..] {
            if !m.starts_with(prefix) {
                break;
            }
            let m_str = m.as_str();
            if m_str != prefix && !upstream_set.contains(m_str) {
                let sc = score_for_midashi(m_str);
                if sc > 0 {
                    extra_scored.push((m_str, sc, m_str.chars().count()));
                }
            }
        }
        if let Some(cm) = single_ctx_map {
            // sorted_midashi に未登録（midashi_scores に不在）の文脈専用見出し語のみ追加すれば重複しないため FxHashSet 不要
            for (m, &ctx_bonus) in cm {
                let m_str = m.as_str();
                if ctx_bonus > 0
                    && m_str.starts_with(prefix)
                    && m_str != prefix
                    && !upstream_set.contains(m_str)
                    && !self.completion_index.midashi_scores.contains_key(m_str)
                {
                    let sc = ctx_bonus.saturating_mul(10);
                    extra_scored.push((m_str, sc, m_str.chars().count()));
                }
            }
        } else if !multi_ctx_maps.is_empty() {
            let mut seen_ctx_extra: FxHashSet<&'a str> = FxHashSet::default();
            for cm in &multi_ctx_maps {
                for m in cm.keys() {
                    let m_str = m.as_str();
                    if m_str.starts_with(prefix)
                        && m_str != prefix
                        && !upstream_set.contains(m_str)
                        && !self.completion_index.midashi_scores.contains_key(m_str)
                        && seen_ctx_extra.insert(m_str)
                    {
                        let sc = score_for_midashi(m_str);
                        if sc > 0 {
                            extra_scored.push((m_str, sc, m_str.chars().count()));
                        }
                    }
                }
            }
        }

        // スコア付き候補が upstream にもインデックスにも 1 件もなければ変更不要
        if scored_candidates.is_empty() && extra_scored.is_empty() {
            return None;
        }

        // upstream に無かった追加候補は上位 MAX_INJECTED_COMPLETIONS 件までに制限
        const MAX_INJECTED_COMPLETIONS: usize = 16;
        const MAX_TOTAL_COMPLETIONS: usize = 64;

        extra_scored.sort_unstable_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| a.2.cmp(&b.2))
                .then_with(|| a.0.cmp(b.0))
        });
        for (m, sc, char_len) in extra_scored.into_iter().take(MAX_INJECTED_COMPLETIONS) {
            scored_candidates.push((m, sc, false, char_len, usize::MAX));
        }

        // スコア付き候補全体の整列:
        // 1. スコア降順
        // 2. upstream に実在する候補を優先
        // 3. 文字数の短い基本見出し語を優先
        // 4. upstream 元の順位 → 辞書順
        scored_candidates.sort_unstable_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| a.3.cmp(&b.3))
                .then_with(|| a.4.cmp(&b.4))
                .then_with(|| a.0.cmp(b.0))
        });

        let mut result: Vec<&'a str> =
            Vec::with_capacity(upstream_cands.len().max(scored_candidates.len()).min(MAX_TOTAL_COMPLETIONS));
        let mut emitted: FxHashSet<&'a str> =
            FxHashSet::with_capacity_and_hasher(MAX_TOTAL_COMPLETIONS, FxBuildHasher::default());

        for (m, _, _, _, _) in scored_candidates {
            if result.len() >= MAX_TOTAL_COMPLETIONS {
                break;
            }
            if emitted.insert(m) {
                result.push(m);
            }
        }

        for &cand in upstream_cands {
            if result.len() >= MAX_TOTAL_COMPLETIONS {
                break;
            }
            if emitted.insert(cand) {
                result.push(cand);
            }
        }

        Some(result)
    }
}

/// 見出し語補完（opcode 4）のインデックス対象となる送りなし日本語見出し語か判定する。
#[inline]
fn is_completion_target_midashi(midashi: &str) -> bool {
    if midashi.chars().count() < 2 {
        return false;
    }
    if !matches!(
        crate::okuri::classify_midashi(midashi),
        crate::okuri::MidashiKind::Normal(_)
    ) {
        return false;
    }
    if crate::okuri::parse_okuri_midashi_extended(midashi).is_some() {
        return false;
    }
    let mut has_hiragana = false;
    for c in midashi.chars() {
        if c.is_ascii() || c.is_whitespace() || c.is_control() {
            return false;
        }
        if is_hiragana_char(c) {
            has_hiragana = true;
        }
    }
    has_hiragana
}

/// 辞書ファイル読込の最大許容サイズ（128 MiB）。
const MAX_DICT_FILE_BYTES: u64 = 128 * 1024 * 1024;

/// サイズ上限付きで通常ファイルをバイト列として読み込む（巨大ファイルによる OOM および FIFO/デバイス読込ハング防止）。
fn read_file_with_limit(path: &Path, max_bytes: u64) -> anyhow::Result<Vec<u8>> {
    let file = fs::File::open(path)?;
    let meta = file.metadata()?;
    read_opened_regular_file(file, &meta, path, max_bytes)
}

/// シンボリックリンク追従を拒否（CWE-59 / TCC 境界悪用防止）し、オープン前後の `(dev, ino)` 同一実体検証により
/// TOCTOU 競合も遮断して seed ファイルを読み込む。ファイルが存在しない場合のみ `Ok(None)` を返す。
fn read_seed_file_nofollow_if_exists(path: &Path, max_bytes: u64) -> anyhow::Result<Option<Vec<u8>>> {
    let sym_meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if sym_meta.file_type().is_symlink() {
        anyhow::bail!("refusing to follow symlink seed file: {}", path.display());
    }
    if !sym_meta.file_type().is_file() {
        anyhow::bail!("not a regular file: {}", path.display());
    }

    let file = fs::File::open(path)?;
    let open_meta = file.metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if sym_meta.dev() != open_meta.dev() || sym_meta.ino() != open_meta.ino() {
            anyhow::bail!(
                "seed file changed concurrently during open (TOCTOU detected): {}",
                path.display()
            );
        }
    }
    read_opened_regular_file(file, &open_meta, path, max_bytes).map(Some)
}

fn read_opened_regular_file(
    file: fs::File,
    meta: &fs::Metadata,
    path: &Path,
    max_bytes: u64,
) -> anyhow::Result<Vec<u8>> {
    use std::io::Read;

    if !meta.file_type().is_file() {
        anyhow::bail!("not a regular file: {}", path.display());
    }
    if meta.len() > max_bytes {
        anyhow::bail!(
            "file exceeds maximum supported size ({max_bytes} bytes): {}",
            path.display()
        );
    }
    let prealloc = (meta.len() as usize)
        .min(max_bytes as usize)
        .min(16 * 1024 * 1024);
    let mut buf = Vec::with_capacity(prealloc);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)?;
    if (buf.len() as u64) > max_bytes {
        anyhow::bail!(
            "file exceeds maximum supported size ({max_bytes} bytes): {}",
            path.display()
        );
    }
    Ok(buf)
}

/// マップからスコアを取得する。
/// expand_aliases() によりロード時にエイリアスが展開済みのため、O(1) の HashMap::get のみで完結する。
#[inline]
fn get_score(map: &FxHashMap<String, u64>, target: &str) -> u64 {
    map.get(target).copied().unwrap_or(0)
}

/// 文字が平仮名（`ぁ`..=`ん`）か判定する。
#[inline]
fn is_hiragana_char(c: char) -> bool {
    ('\u{3041}'..='\u{3096}').contains(&c)
}

/// 送り仮名付きの単語（末尾が平仮名で、かつ非平仮名の語幹を含む語、例: "切る", "確認する", "受け入れる"）から、
/// SKK の送りあり変換で用いられる語幹エイリアス（平仮名の直前で切り出したプレフィックス、例: "切", "確認", "受け入れ", "受"）を抽出する。
/// 純粋な漢字熟語やカタカナ語（例: "漁港", "時間", "包丁", "ヘリコプター"）からは一切プレフィックスを生成しない。
fn okuri_stem_aliases(word: &str) -> Vec<&str> {
    let mut chars = word.chars();
    let Some(last_char) = chars.next_back() else {
        return Vec::new();
    };
    if !is_hiragana_char(last_char) {
        return Vec::new();
    }
    if !word.chars().any(|c| !is_hiragana_char(c)) {
        return Vec::new();
    }

    let mut stems = Vec::new();
    for (idx, ch) in word.char_indices().skip(1) {
        // 平仮名が始まる位置でのみ切り出すことで、漢字連続（"確認" → "確" 等）の途中切断を完全に防ぐ
        if is_hiragana_char(ch) {
            let prefix = &word[..idx];
            if prefix.chars().any(|c| !is_hiragana_char(c)) {
                stems.push(prefix);
            }
        }
    }
    stems
}

/// スコア 0 のエントリおよび空となった内側マップを除去する。
/// ロード時・プリセット適用後にメモリ上のデータを正規化し、無効なルールが文脈判定やキャッシュを汚染するのを防ぐ。
fn prune_zero_and_empty_maps(map: &mut FxHashMap<String, FxHashMap<String, u64>>) {
    map.retain(|_, inner| {
        inner.retain(|_, &mut score| score > 0);
        !inner.is_empty()
    });
}

/// frequencies マップの内部マップに送りあり語幹エイリアスを展開する。
/// 例: {"切る": 3} に対して "切" をキーとして同スコアを追加（既存値がある場合は大きい方を採用）。
fn expand_map_aliases(map: &mut FxHashMap<String, FxHashMap<String, u64>>) {
    for inner in map.values_mut() {
        expand_inner_aliases(inner);
    }
}

/// context_frequencies マップのキー側とバリュー側の両方に送りあり語幹エイリアスを展開する。
/// キー側: "切る" があれば "切" でも同じマップを参照できるようにエントリを追加（漢字熟語 "時間" → "時" などは展開しない）。
/// バリュー側: 各内部マップの値にも送りあり語幹エイリアスを展開。
fn expand_context_map_aliases(ctx_map: &mut FxHashMap<String, FxHashMap<String, u64>>) {
    // 1. バリュー側のエイリアス展開
    for inner in ctx_map.values_mut() {
        expand_inner_aliases(inner);
    }

    // 2. キー側のエイリアス展開: "切る" があれば語幹 "切" でも参照できるようにする
    let mut aliases: Vec<(String, FxHashMap<String, u64>)> = Vec::new();
    for (k, v) in ctx_map.iter() {
        for stem in okuri_stem_aliases(k) {
            if !ctx_map.contains_key(stem) {
                aliases.push((stem.to_string(), v.clone()));
            }
        }
    }

    for (alias_key, alias_map) in aliases {
        let entry = ctx_map.entry(alias_key).or_default();
        for (cand, score) in alias_map {
            let current = entry.entry(cand).or_insert(0);
            *current = (*current).max(score);
        }
    }
}

/// 内部マップ（候補 → スコア）に対して送りあり語幹エイリアスを双方向に展開する。
/// 例: {"切る": 3} ↔ {"切": 3}（既存値がある場合は大きい方を採用）。
fn expand_inner_aliases(inner: &mut FxHashMap<String, u64>) {
    let mut aliases = Vec::new();
    for (k, &score) in inner.iter() {
        for stem in okuri_stem_aliases(k) {
            let stem_score = inner.get(stem).copied().unwrap_or(0);
            let merged_score = score.max(stem_score);
            aliases.push((stem.to_string(), merged_score));
            if merged_score > score {
                aliases.push((k.clone(), merged_score));
            }
        }
    }

    for (alias_key, score) in aliases {
        let current = inner.entry(alias_key).or_insert(0);
        *current = (*current).max(score);
    }
}

/// 候補文字列から注釈（`;` 以降）を除去した本体文字列を返す。
/// NEON SIMD (`memchr`) により `;` を高速検索する。
#[inline]
pub fn clean_candidate(cand: &str) -> &str {
    match memchr::memchr(b';', cand.as_bytes()) {
        Some(idx) => cand[..idx].trim(),
        None => cand.trim(),
    }
}

/// 送りなし見出しに対する候補として、送り仮名・助詞漏れ・交ぜ書き断片のないクリーンな形状かを 1 パスで判定する。
/// - 保存対象の連体詞・副詞（"斯く", "或る", "必ず" 等） -> true
/// - 丁寧接頭辞＋漢字（"お肉", "お握り", "お母さん", "ご挨拶" 等） -> true
/// - 漢字を含み、かつ末尾が平仮名でない複合語（"食べ物", "丸の内", "消しゴム" 等） -> true
/// - 平仮名と「漢字またはカタカナ」が混在する断片（"貸そ", "右や", "したヤ" 等） -> false
/// - 純粋な単一文字種・記号（"画素", "右矢", "下谷", "→", "ある", "テスト" 等） -> true
#[inline]
pub fn has_clean_okuri_nashi_shape(clean: &str) -> bool {
    if clean.is_empty() {
        return false;
    }
    if crate::okuri::is_preserved_classical_or_adverb(clean) {
        return true;
    }
    let mut chars = clean.chars();
    let Some(first) = chars.next() else {
        return false;
    };

    let (mut has_hiragana, mut has_kanji, mut has_katakana, mut last_is_hiragana) =
        if matches!(first, 'お' | 'ご') {
            let Some(second) = chars.next() else {
                return true;
            };
            if crate::okuri::is_kanji(second) {
                return true;
            }
            let sec_hira = is_hiragana_char(second);
            let sec_kata = !sec_hira
                && (('\u{30A1}'..='\u{30F6}').contains(&second) || second == 'ー');
            (true, false, sec_kata, sec_hira)
        } else {
            let hira = is_hiragana_char(first);
            let kanji = !hira && crate::okuri::is_kanji(first);
            let kata =
                !hira && !kanji && (('\u{30A1}'..='\u{30F6}').contains(&first) || first == 'ー');
            (hira, kanji, kata, hira)
        };

    for c in chars {
        if is_hiragana_char(c) {
            has_hiragana = true;
            last_is_hiragana = true;
        } else {
            last_is_hiragana = false;
            if crate::okuri::is_kanji(c) {
                has_kanji = true;
            } else if ('\u{30A1}'..='\u{30F6}').contains(&c) || c == 'ー' {
                has_katakana = true;
            }
        }
    }

    if has_kanji && !last_is_hiragana {
        return true;
    }
    !(has_hiragana && (has_kanji || has_katakana))
}

/// 送りなし見出しに対する候補として、辞書未掲載時に「漢字/カタカナ＋平仮名（送り仮名・助詞漏れ・交ぜ書き断片）」とみなすか判定する。
/// 例: "貸そ", "右や", "左や", "上や", "解そ", "したヤ", "書こ", "点けん" などは true。
/// 純粋な漢字・カタカナ・記号（"画素", "右矢", "下谷", "→"）や、敬語接頭辞＋漢字（"お肉"）は false。
pub fn is_unverified_okuri_fragment(cand_clean: &str) -> bool {
    let s = if let Some(rest) = cand_clean
        .strip_prefix('お')
        .or_else(|| cand_clean.strip_prefix('ご'))
    {
        if rest.chars().next().is_some_and(crate::okuri::is_kanji) {
            rest
        } else {
            cand_clean
        }
    } else {
        cand_clean
    };

    let mut has_hiragana = false;
    let mut has_kanji_or_katakana = false;
    for c in s.chars() {
        if ('\u{3041}'..='\u{3096}').contains(&c) {
            has_hiragana = true;
        } else if crate::okuri::is_kanji(c)
            || ('\u{30A1}'..='\u{30F6}').contains(&c)
            || c == 'ー'
        {
            has_kanji_or_katakana = true;
        }
        if has_hiragana && has_kanji_or_katakana {
            return true;
        }
    }
    false
}

/// SKK 辞書エントリの候補部分（`/[る/着/切/伐/]/[り/切/]/` や `/変換/返還/`）から、
/// 送り仮名ブロック `[...]` や注釈 `;...` を解析し、純粋な候補文字列のリストを返す。
pub fn parse_dict_line_candidates(cands_part: &str) -> Vec<String> {
    let mut candidates: Vec<&str> = Vec::new();
    let mut seen: Option<FxHashSet<&str>> = None;
    let trimmed = cands_part.trim_matches('/');
    if trimmed.is_empty() {
        return Vec::new();
    }

    let mut in_bracket = false;
    let mut is_first_in_bracket = false;

    for part in trimmed.split('/') {
        let mut p = part;
        if p.starts_with('[') {
            in_bracket = true;
            is_first_in_bracket = true;
            p = &p[1..];
        }

        let ends_bracket = p.ends_with(']');
        if ends_bracket {
            p = &p[..p.len() - 1];
        }

        if in_bracket && is_first_in_bracket {
            // 送り仮名ブロックの最初の要素は「送り仮名」（例: "る", "り"）なので候補ではない
            is_first_in_bracket = false;
        } else if !p.is_empty() {
            let cand_text = clean_candidate(p);
            crate::encoding::push_unique_str(&mut candidates, &mut seen, cand_text);
        }

        if ends_bracket {
            in_bracket = false;
        }
    }

    candidates.into_iter().map(|s| s.to_string()).collect()
}

pub type SharedPredictor = Arc<RwLock<FrequencyPredictor>>;

/// テスト専用: 所有権版の rank_candidates
#[cfg(test)]
impl FrequencyPredictor {
    pub fn rank_candidates<S: AsRef<str>>(
        &self,
        context: &[S],
        midashi: &str,
        candidates: &[String],
    ) -> Vec<String> {
        self.rank_candidates_with_annotation(context, midashi, candidates, false)
    }

    pub fn rank_candidates_with_annotation<S: AsRef<str>>(
        &self,
        context: &[S],
        midashi: &str,
        candidates: &[String],
        annotation_priority: bool,
    ) -> Vec<String> {
        let borrowed: Vec<&str> = candidates.iter().map(|s| s.as_str()).collect();
        let ranked =
            self.rank_candidates_borrowed(context, midashi, &borrowed, annotation_priority);
        ranked.into_iter().map(|s| s.to_string()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predictor_ranking_by_frequency() {
        let mut predictor = FrequencyPredictor::new(None);
        let candidates = vec!["愛".to_string(), "相".to_string(), "藍".to_string()];

        // 初期状態ではスコアがないため元の順序を維持
        let ranked = predictor.rank_candidates(&[] as &[String], "あい", &candidates);
        assert_eq!(ranked, vec!["愛", "相", "藍"]);

        // seed データを直接設定（手動編集を模倣）
        predictor.frequencies.insert("あい".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("相".to_string(), 2);
            m.insert("藍".to_string(), 7);
            m
        });
        predictor.expand_aliases();

        let ranked_after = predictor.rank_candidates(&[] as &[String], "あい", &candidates);
        assert_eq!(ranked_after, vec!["藍", "相", "愛"]);
    }

    #[test]
    fn kanji_context_cooccurrence_ranking() {
        let mut predictor = FrequencyPredictor::new(None);
        let candidates = vec!["着る".to_string(), "切る".to_string(), "伐る".to_string()];
        let stem_candidates = vec!["着".to_string(), "切".to_string(), "伐".to_string()];

        // seed データを直接設定（手動編集を模倣）
        predictor.context_frequencies.insert("肉".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("切る".to_string(), 3);
            m
        });
        predictor.context_frequencies.insert("服".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("着る".to_string(), 2);
            m
        });
        predictor.context_frequencies.insert("木".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("伐る".to_string(), 4);
            m
        });
        predictor.expand_aliases();

        // 1. 文脈「肉」のとき、「切る」（および語幹「切」）が第1候補
        let ranked_niku = predictor.rank_candidates(&["肉".to_string()], "きる", &candidates);
        assert_eq!(ranked_niku[0], "切る");
        let ranked_niku_stem =
            predictor.rank_candidates(&["肉".to_string()], "きr", &stem_candidates);
        assert_eq!(ranked_niku_stem[0], "切");

        // 2. 文脈「服」のとき、「着る」（および語幹「着」）が第1候補
        let ranked_fuku = predictor.rank_candidates(&["服".to_string()], "きる", &candidates);
        assert_eq!(ranked_fuku[0], "着る");
        let ranked_fuku_stem =
            predictor.rank_candidates(&["服".to_string()], "きr", &stem_candidates);
        assert_eq!(ranked_fuku_stem[0], "着");

        // 3. 文脈「木」のとき、「伐る」（および語幹「伐」）が第1候補
        let ranked_ki = predictor.rank_candidates(&["木".to_string()], "きる", &candidates);
        assert_eq!(ranked_ki[0], "伐る");
        let ranked_ki_stem =
            predictor.rank_candidates(&["木".to_string()], "きr", &stem_candidates);
        assert_eq!(ranked_ki_stem[0], "伐");

        // 4. 文脈キー側の柔軟照合: 辞書キーが「切る」でも、文脈が語幹「切」でヒットすること
        predictor.context_frequencies.insert("切る".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("包丁".to_string(), 10);
            m
        });
        predictor.expand_aliases();
        let nouchi_cands = vec!["包丁".to_string(), "庖丁".to_string()];
        let ranked_hocho =
            predictor.rank_candidates(&["切".to_string()], "ほうちょう", &nouchi_cands);
        assert_eq!(ranked_hocho[0], "包丁");
    }

    #[test]
    fn test_import_from_skk_dict() {
        use std::io::Write;
        use tempfile::NamedTempFile;

        // ダミーの SKK 辞書ファイルを作成（macSKK の送りありブロック形式を含む）
        let mut dict_file = NamedTempFile::new().unwrap();
        writeln!(dict_file, ";; okuri-ari entries.").unwrap();
        writeln!(dict_file, "きr /[る/着/切;注釈/伐/]/[り/切/]/").unwrap();
        writeln!(dict_file, ";; okuri-nasi entries.").unwrap();
        writeln!(dict_file, "ふく /服/吹く/副/").unwrap();

        // テスト用の JSON 保存先
        let json_file = NamedTempFile::new().unwrap();

        let mut predictor = FrequencyPredictor::new(Some(json_file.path().to_path_buf()));
        // 既存の context_frequencies が保持されることを確認するため追加
        predictor.context_frequencies.insert("肉".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("切".to_string(), 10);
            m
        });

        // インポート実行
        predictor.import_from_skk_dict(dict_file.path()).unwrap();

        // frequencies が正しくインポートされているか確認
        // 送りブロック `/[る/着/切;注釈/伐/]/[り/切/]/` から "着"=3, "切"=2, "伐"=1 となること
        // "[る" や "]" などのゴミが一切含まれないこと
        let kir_freqs = predictor.frequencies.get("きr").unwrap();
        assert!(!kir_freqs.contains_key("[る"));
        assert!(!kir_freqs.contains_key("]"));
        assert_eq!(kir_freqs.get("着").copied().unwrap_or(0), 3);
        assert_eq!(kir_freqs.get("切").copied().unwrap_or(0), 2);
        assert_eq!(kir_freqs.get("伐").copied().unwrap_or(0), 1);

        // 注釈付き候補（例: "切;注釈あり"）でもスコア照合できていること
        let ranked = predictor.rank_candidates(
            &[] as &[String],
            "きr",
            &[
                "伐".to_string(),
                "切;注釈あり".to_string(),
                "着".to_string(),
            ],
        );
        assert_eq!(ranked[0], "着");
        assert_eq!(ranked[1], "切;注釈あり");
        assert_eq!(ranked[2], "伐");

        // "ふく": 服=3, 吹く=2, 副=1
        let fuku_freqs = predictor.frequencies.get("ふく").unwrap();
        assert_eq!(fuku_freqs.get("服").copied().unwrap_or(0), 3);
        assert_eq!(fuku_freqs.get("吹く").copied().unwrap_or(0), 2);
        assert_eq!(fuku_freqs.get("副").copied().unwrap_or(0), 1);

        // context_frequencies が維持されているか確認
        let niku_ctx = predictor.context_frequencies.get("肉").unwrap();
        assert_eq!(niku_ctx.get("切").copied().unwrap_or(0), 10);

        // ファイルにも保存されているか確認
        let mut loaded = FrequencyPredictor::new(Some(json_file.path().to_path_buf()));
        loaded.load(json_file.path()).unwrap();
        assert_eq!(
            loaded
                .frequencies
                .get("きr")
                .unwrap()
                .get("着")
                .copied()
                .unwrap_or(0),
            3
        );
    }

    #[test]
    fn test_import_from_skk_dict_updates_latest_order_and_preserves_removed_entries() {
        use std::io::Write;
        use tempfile::NamedTempFile;

        let json_file = NamedTempFile::new().unwrap();

        // 1 回目の辞書: きr = 切/着/伐、あい = 愛/相
        let mut dict1 = NamedTempFile::new().unwrap();
        writeln!(dict1, "きr /[る/切/着/伐/]/").unwrap();
        writeln!(dict1, "あい /愛/相/").unwrap();

        let mut predictor = FrequencyPredictor::new(Some(json_file.path().to_path_buf()));
        predictor.import_from_skk_dict(dict1.path()).unwrap();
        assert_eq!(predictor.frequencies["あい"]["愛"], 2);
        assert_eq!(predictor.frequencies["あい"]["相"], 1);

        // 2 回目の辞書: きr は除外、あい は 相/愛 へ順位逆転
        let mut dict2 = NamedTempFile::new().unwrap();
        writeln!(dict2, "あい /相/愛/").unwrap();

        let mut predictor2 = FrequencyPredictor::new(Some(json_file.path().to_path_buf()));
        predictor2.import_from_skk_dict(dict2.path()).unwrap();

        // 現存する「あい」は過去の max で同点にならず最新の 相=2, 愛=1 へ更新されること
        assert_eq!(predictor2.frequencies["あい"]["相"], 2);
        assert_eq!(predictor2.frequencies["あい"]["愛"], 1);
        // 辞書から除外された「きr」のスコアは消えずに保持されること
        assert_eq!(predictor2.frequencies["きr"]["切"], 3);
        assert_eq!(predictor2.frequencies["きr"]["着"], 2);
        assert_eq!(predictor2.frequencies["きr"]["伐"], 1);
    }

    #[test]
    fn test_ranking_hierarchy_context_beats_user_freq_beats_annotation() {
        let mut predictor = FrequencyPredictor::new(None);
        // ユーザー辞書順: 「謎造語ユーザー語」=3 > 「時間」=2 > 「時間;注釈」等
        // 非文脈時はシステム辞書・注釈ボーナス（100点）があってもユーザー辞書順が最優先で維持されること
        predictor.frequencies.insert("きr".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("着".to_string(), 3);
            m.insert("切".to_string(), 2);
            m.insert("伐".to_string(), 1);
            m
        });
        predictor.frequencies.insert("てすと".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("謎造語xyz".to_string(), 2);
            m.insert("時間".to_string(), 1);
            m
        });
        predictor.context_frequencies.insert("肉".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("切る".to_string(), 10);
            m
        });
        predictor.expand_aliases();

        // 1. 非文脈時: 注釈・システム辞書掲載の有無にかかわらずユーザー辞書順（着 > 切 > 伐）を再現
        let ranked_no_ctx = predictor.rank_candidates_with_annotation(
            &[] as &[String],
            "きr",
            &["伐;注釈".to_string(), "切;注釈".to_string(), "着".to_string()],
            true,
        );
        assert_eq!(ranked_no_ctx, vec!["着", "切;注釈", "伐;注釈"]);

        // ユーザー辞書 1 位の未掲載語も、辞書掲載語（2 位）より上位を維持すること
        let ranked_user_custom = predictor.rank_candidates_with_annotation(
            &[] as &[String],
            "てすと",
            &["東京".to_string(), "時間".to_string(), "謎造語xyz".to_string()],
            true,
        );
        assert_eq!(ranked_user_custom, vec!["謎造語xyz", "時間", "東京"]);

        // 2. 文脈一致時: ユーザー辞書 1 位の「着」より文脈候補「切」が確実に第 1 候補になること
        let ranked_niku = predictor.rank_candidates_with_annotation(
            &["肉".to_string()],
            "きr",
            &["着".to_string(), "切;注釈".to_string(), "伐".to_string()],
            true,
        );
        assert_eq!(ranked_niku[0], "切;注釈");
    }

    #[test]
    fn test_init_seed_and_merge_default_presets() {
        use tempfile::NamedTempFile;

        let json_file = NamedTempFile::new().unwrap();
        let mut predictor = FrequencyPredictor::new(Some(json_file.path().to_path_buf()));

        // 初期状態では context_frequencies は空
        assert!(predictor.context_frequencies.is_empty());

        // init_seed を実行
        predictor.init_seed(false).unwrap();

        // デフォルトプリセットの代表的ペアが読み込まれていること
        assert_eq!(
            predictor
                .context_frequencies
                .get("服")
                .unwrap()
                .get("着る")
                .copied()
                .unwrap_or(0),
            10
        );
        assert_eq!(
            predictor
                .context_frequencies
                .get("肉")
                .unwrap()
                .get("切る")
                .copied()
                .unwrap_or(0),
            10
        );
        assert_eq!(
            predictor
                .context_frequencies
                .get("時間")
                .unwrap()
                .get("計る")
                .copied()
                .unwrap_or(0),
            10
        );

        // 保存された JSON ファイルには中間プレフィックス（"プ" 等）が混入していないこと
        let raw_saved: FrequencyPredictor =
            serde_json::from_str(&fs::read_to_string(json_file.path()).unwrap()).unwrap();
        assert!(!raw_saved.context_frequencies.contains_key("プ"));

        // ファイルから再ロードしても正しく永続化・メモリ上エイリアス展開されていること
        let reloaded = FrequencyPredictor::new(Some(json_file.path().to_path_buf()));
        assert_eq!(
            reloaded
                .context_frequencies
                .get("服")
                .unwrap()
                .get("着る")
                .copied()
                .unwrap_or(0),
            10
        );
        assert_eq!(
            reloaded
                .context_frequencies
                .get("服")
                .unwrap()
                .get("着")
                .copied()
                .unwrap_or(0),
            10
        );
        // 手動作成アンカープリセット（787 キー / 900 ペア、送り仮名語幹展開後 819 キー）および主要同音グループが含まれ、
        // スコア 10 未満の自動生成データが混入していないことを検証する
        assert_eq!(raw_saved.context_frequencies.len(), 787);
        assert_eq!(reloaded.context_frequencies.len(), 819);
        assert_eq!(
            reloaded
                .context_frequencies
                .get("豚肉")
                .and_then(|m| m.get("切"))
                .copied(),
            Some(10)
        );
        assert_eq!(
            reloaded
                .context_frequencies
                .get("冬服")
                .and_then(|m| m.get("着"))
                .copied(),
            Some(10)
        );
        assert_eq!(reloaded.resolve_context_key("烏龍茶"), Some("茶"));
        assert_eq!(
            reloaded
                .context_frequencies
                .get("写真")
                .and_then(|m| m.get("撮"))
                .copied(),
            Some(10)
        );
        assert_eq!(
            reloaded
                .context_frequencies
                .get("写真")
                .and_then(|m| m.get("取"))
                .copied(),
            None
        );
        assert!(
            raw_saved
                .context_frequencies
                .values()
                .flat_map(|m| m.values())
                .all(|&score| score >= 10),
            "default-seed.json must contain only manual anchor entries (score >= 10)"
        );
        assert_eq!(
            reloaded
                .context_frequencies
                .get("切手")
                .and_then(|m| m.get("貼"))
                .copied(),
            Some(10)
        );
        assert_eq!(
            reloaded
                .context_frequencies
                .get("シャツ")
                .and_then(|m| m.get("着"))
                .copied(),
            Some(10)
        );
        assert_eq!(
            reloaded
                .context_frequencies
                .get("スニーカー")
                .and_then(|m| m.get("履"))
                .copied(),
            Some(10)
        );
    }

    #[test]
    fn test_corrupted_json_protects_against_overwrite() {
        use std::io::Write;
        use tempfile::NamedTempFile;

        let mut json_file = NamedTempFile::new().unwrap();
        // 壊れた JSON（構文エラー）を書き込む
        json_file
            .write_all(b"{ \"frequencies\": { broken json ...")
            .unwrap();

        let mut predictor = FrequencyPredictor::new(Some(json_file.path().to_path_buf()));
        // 構文エラーのファイルが存在する場合、init_seed(false) はエラーを返し、上書き保存しないこと
        assert!(predictor.init_seed(false).is_err());

        // ダミーの SKK 辞書
        let mut dict_file = NamedTempFile::new().unwrap();
        writeln!(dict_file, "ふく /服/").unwrap();

        // import_from_skk_dict もエラーを返し、上書き保存しないこと
        assert!(predictor.import_from_skk_dict(dict_file.path()).is_err());

        // 元の壊れたファイル内容が保持されていること（空やデフォルトで上書きされていないこと）
        let content = fs::read_to_string(json_file.path()).unwrap();
        assert!(content.contains("broken json"));
    }

    #[test]
    fn test_should_rank_fast_path() {
        let mut predictor = FrequencyPredictor::new(None);
        // ルールが何もない場合は false
        assert!(!predictor.should_rank(&[] as &[String], "とうきょう"));
        assert!(!predictor.should_rank(&["服".to_string()], "とうきょう"));

        // 文脈ルールがある場合は true
        predictor.context_frequencies.insert("服".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("着る".to_string(), 10);
            m
        });
        predictor.expand_aliases();
        assert!(predictor.should_rank(&["服".to_string()], "きr"));
        // 文脈と一致しない場合は false
        assert!(!predictor.should_rank(&["車".to_string()], "きr"));

        // 単語頻度ルールがある場合は true
        predictor.frequencies.insert("あい".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("愛".to_string(), 5);
            m
        });
        predictor.expand_aliases();
        assert!(predictor.should_rank(&[] as &[String], "あい"));
    }

    #[test]
    fn test_tedare_ranking() {
        let mut predictor = FrequencyPredictor::new(None);
        predictor.frequencies.insert("てだr".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("手練".to_string(), 2);
            m.insert("手".to_string(), 2);
            m
        });
        predictor.expand_aliases();
        let candidates = vec!["手だ", "手練", "て誰", "手足"];

        // 小文字 "てだr" での並び替え
        assert!(predictor.should_rank(&[] as &[String], "てだr"));
        let ranked =
            predictor.rank_candidates_borrowed(&[] as &[&str], "てだr", &candidates, false);
        assert_eq!(ranked[0], "手練");

        // 大文字 "てだR" でも小文字正規化によりヒットすること
        assert!(predictor.should_rank(&[] as &[String], "てだR"));
        let ranked_upper =
            predictor.rank_candidates_borrowed(&[] as &[&str], "てだR", &candidates, false);
        assert_eq!(ranked_upper[0], "手練");
    }

    #[test]
    fn test_annotation_priority_scoring() {
        let predictor = FrequencyPredictor::new(None);
        // 注釈付き候補、大辞林にある語、辞書にない造語
        let candidates = vec![
            "謎造語xyz".to_string(),
            "時間;time".to_string(), // 注釈付き (+100)
            "東京".to_string(),      // システム辞書掲載語 (+100)
        ];

        // annotation_priority = true の場合、注釈・辞書語が優先昇格する
        let ranked = predictor.rank_candidates_with_annotation(
            &[] as &[String],
            "とうきょう",
            &candidates,
            true,
        );
        assert_ne!(ranked[0], "謎造語xyz");
        assert_eq!(ranked[2], "謎造語xyz"); // 辞書外の造語が最下位に沈む

        // annotation_priority = false の場合、元の順序が維持される
        let unranked = predictor.rank_candidates_with_annotation(
            &[] as &[String],
            "とうきょう",
            &candidates,
            false,
        );
        assert_eq!(unranked[0], "謎造語xyz");
    }

    #[test]
    fn test_okuri_nashi_prioritizes_clean_candidates_over_fragments() {
        let mut predictor = FrequencyPredictor::new(None);

        // 1. 「がそ」: azooKey が "貸そ"（動詞未然・意志形断片）を先頭に返しても、"画素" が第1候補に昇格する
        let gaso_cands = vec!["貸そ".to_string(), "画素".to_string()];
        let ranked_gaso =
            predictor.rank_candidates_with_annotation(&[] as &[String], "がそ", &gaso_cands, true);
        assert_eq!(ranked_gaso, vec!["画素", "貸そ"]);

        // 2. 「みぎや」: 両方とも大辞林未掲載でも、送り仮名・助詞混じり断片 "右や" より純粋な漢字・記号 ("→", "右矢") が優先される
        predictor.frequencies.insert("みぎや".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("→".to_string(), 1);
            m
        });
        predictor.expand_aliases();
        assert!(predictor.is_top_freq_candidate_missing("みぎや", &["右矢", "右や"]));
        assert!(!predictor.is_top_freq_candidate_missing("みぎや", &["右矢", "右や", "→"]));

        let migiya_cands = vec!["右や".to_string(), "右矢".to_string(), "→".to_string()];
        let ranked_migiya = predictor.rank_candidates_with_annotation(
            &[] as &[String],
            "みぎや",
            &migiya_cands,
            true,
        );
        assert_eq!(ranked_migiya, vec!["→", "右矢", "右や"]);

        // 3. is_unverified_okuri_fragment および 1 パス形状判定 has_clean_okuri_nashi_shape 単体検証
        assert!(is_unverified_okuri_fragment("貸そ"));
        assert!(is_unverified_okuri_fragment("右や"));
        assert!(is_unverified_okuri_fragment("したヤ"));
        assert!(!is_unverified_okuri_fragment("画素"));
        assert!(!is_unverified_okuri_fragment("右矢"));
        assert!(!is_unverified_okuri_fragment("→"));
        assert!(!is_unverified_okuri_fragment("お肉"));

        assert!(!has_clean_okuri_nashi_shape("貸そ"));
        assert!(!has_clean_okuri_nashi_shape("右や"));
        assert!(!has_clean_okuri_nashi_shape("したヤ"));
        assert!(!has_clean_okuri_nashi_shape("おヤツ"));
        assert!(has_clean_okuri_nashi_shape("画素"));
        assert!(has_clean_okuri_nashi_shape("右矢"));
        assert!(has_clean_okuri_nashi_shape("→"));
        assert!(has_clean_okuri_nashi_shape("お肉"));
        assert!(has_clean_okuri_nashi_shape("お握り"));
        assert!(has_clean_okuri_nashi_shape("食べ物"));
        assert!(has_clean_okuri_nashi_shape("消しゴム"));
        assert!(has_clean_okuri_nashi_shape("或る"));

        // 4. カタカナ＋平仮名の交ぜ書き断片（"したヤ"）が、辞書未掲載同士でも純漢字候補より後方に沈むこと
        let shitaya_cands = vec!["したヤ".to_string(), "下谷固有名".to_string()];
        let ranked_shitaya = predictor.rank_candidates_with_annotation(
            &[] as &[String],
            "したや",
            &shitaya_cands,
            true,
        );
        assert_eq!(ranked_shitaya, vec!["下谷固有名", "したヤ"]);
    }

    #[test]
    fn test_expand_aliases_only_strips_trailing_okurigana_not_noun_prefixes() {
        let mut predictor = FrequencyPredictor::new(None);
        predictor.frequencies.insert("ぎょこう".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("漁港".to_string(), 1);
            m
        });
        predictor.frequencies.insert("よみこm".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("読み込".to_string(), 1);
            m
        });
        predictor.context_frequencies.insert("時間".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("割く".to_string(), 10);
            m
        });
        predictor
            .context_frequencies
            .insert("ヘリコプター".to_string(), {
                let mut m = FxHashMap::default();
                m.insert("飛ばす".to_string(), 10);
                m
            });
        predictor
            .context_frequencies
            .insert("確認する".to_string(), {
                let mut m = FxHashMap::default();
                m.insert("事項".to_string(), 10);
                m
            });

        predictor.expand_aliases();

        // 1. 漢字・カタカナ名詞の先頭部分文字列（"漁", "読", "読み", "時", "ヘリコプタ"）が生成されないこと
        let gyokou_map = predictor.frequencies.get("ぎょこう").unwrap();
        assert_eq!(gyokou_map.get("漁港"), Some(&1));
        assert!(!gyokou_map.contains_key("漁"));

        let yomikom_map = predictor.frequencies.get("よみこm").unwrap();
        assert_eq!(yomikom_map.get("読み込"), Some(&1));
        assert!(!yomikom_map.contains_key("読"));
        assert!(!yomikom_map.contains_key("読み"));

        assert!(!predictor.context_frequencies.contains_key("時"));
        assert!(!predictor.context_frequencies.contains_key("ヘリコプタ"));

        // 2. 送り仮名付きの動詞・サ変動詞（"割く" -> "割", "飛ばす" -> "飛ば"/"飛", "確認する" -> "確認"）は展開されること
        let jikan_map = predictor.context_frequencies.get("時間").unwrap();
        assert_eq!(jikan_map.get("割く"), Some(&10));
        assert_eq!(jikan_map.get("割"), Some(&10));

        let heli_map = predictor.context_frequencies.get("ヘリコプター").unwrap();
        assert_eq!(heli_map.get("飛ばす"), Some(&10));
        assert_eq!(heli_map.get("飛ば"), Some(&10));
        assert_eq!(heli_map.get("飛"), Some(&10));

        let kakunin_stem_map = predictor.context_frequencies.get("確認").unwrap();
        assert_eq!(kakunin_stem_map.get("事項"), Some(&10));
    }

    #[test]
    fn test_affix_midashi_preserves_skk_order_without_annotation_hijack() {
        let predictor = FrequencyPredictor::new(None);
        // SKK-JISYO.L の `さい> /再/最/歳;?/` や `ひ> /被/非/乾;.../` で、
        // 注釈付きの末尾候補（`歳;?`, `乾;...`）が主要接頭語（`再`, `被`）を追い越さないこと
        let sai_prefix = ["再", "最", "歳;?"];
        let ranked_sai =
            predictor.rank_candidates_borrowed(&[] as &[&str], "さい>", &sai_prefix, true);
        assert_eq!(ranked_sai, vec!["再", "最", "歳;?"]);

        let hi_prefix = ["被", "非", "乾;かわく"];
        let ranked_hi =
            predictor.rank_candidates_borrowed(&[] as &[&str], "ひ>", &hi_prefix, true);
        assert_eq!(ranked_hi, vec!["被", "非", "乾;かわく"]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_rank_candidates_with_expired_deadline_skips_cold_ffi_and_reports() {
        use std::time::{Duration, Instant};

        let predictor = FrequencyPredictor::new(None);
        // 「時間」だけ事前にシステム辞書キャッシュへ載せておく
        assert!(crate::system_dict::is_annotated_or_in_dict("時間", None));

        let expired = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(Instant::now);
        let cold_a = "予算超過未キャッシュテスト語A999111";
        let cold_b = "予算超過未キャッシュテスト語B999222";
        let cands = [cold_a, "時間", cold_b];

        let (ranked, skipped) = predictor.rank_candidates_borrowed_with_deadline(
            &[] as &[&str],
            "じかん",
            &cands,
            true,
            Some(expired),
        );

        // キャッシュ済みの「時間」は加点されて第1候補に昇格する
        assert_eq!(ranked.first().copied(), Some("時間"));
        // 未キャッシュの2語はコールド FFI をスキップしたことが報告される
        assert!(skipped.contains(&cold_a));
        assert!(skipped.contains(&cold_b));
        assert!(!skipped.contains(&"時間"));
    }

    #[test]
    fn test_atomic_save_permissions_and_saturating_score_overflow() {
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("freq.json");

        let mut predictor = FrequencyPredictor::new_unloaded(Some(path.clone()));
        predictor.frequencies.insert("てすと".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("テスト".to_string(), u64::MAX);
            m
        });
        predictor.context_frequencies.insert("文脈".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("テスト".to_string(), u64::MAX);
            m
        });
        predictor.save().unwrap();

        assert!(path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // u64::MAX のスコアや context_score * 10 でもオーバーフローパニックしないこと
        let ranked = predictor.rank_candidates_borrowed(
            &["文脈"],
            "てすと",
            &["他候補", "テスト"],
            true,
        );
        assert_eq!(ranked[0], "テスト");
    }

    #[test]
    fn test_read_file_with_limit_rejects_oversized_and_non_regular_file() {
        use std::io::Write;
        use tempfile::{NamedTempFile, TempDir};

        let mut file = NamedTempFile::new().unwrap();
        file.write_all(b"0123456789").unwrap();

        assert_eq!(read_file_with_limit(file.path(), 10).unwrap(), b"0123456789");
        assert!(read_file_with_limit(file.path(), 9).is_err());

        // ディレクトリ等の非通常ファイルは読込拒否されること
        let dir = TempDir::new().unwrap();
        assert!(read_file_with_limit(dir.path(), 1024).is_err());
    }

    #[test]
    fn test_has_context_rules() {
        let mut predictor = FrequencyPredictor::new(None);
        assert!(!predictor.has_context_rules("服"));
        assert!(!predictor.has_context_rules("未登録語"));

        predictor.context_frequencies.insert("服".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("着る".to_string(), 10);
            m
        });
        predictor.context_frequencies.insert("確認する".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("事項".to_string(), 10);
            m
        });
        predictor.expand_aliases();

        assert!(predictor.has_context_rules("服"));
        assert!(predictor.has_context_rules("確認"));
        assert!(!predictor.has_context_rules("未登録語"));
    }

    #[test]
    fn test_completion_index_and_ranking_with_frequencies_and_context() {
        let mut predictor = FrequencyPredictor::new(None);
        // 1. 個人頻度 (frequencies) の登録
        predictor.frequencies.insert("かいしゃ".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("会社".to_string(), 3);
            m
        });
        predictor.frequencies.insert("こんかい".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("今回".to_string(), 2);
            m
        });

        // 2. 文脈共起 (context_frequencies): 手動プリセット (10)
        for (ctx, target, sc) in [
            ("病院", "診る", 10u64),
            ("症状", "診る", 10),
            ("木", "伐る", 10),
            ("森林", "伐る", 10),
            ("小説", "書く", 10),
            ("レポート", "書く", 10),
            ("確認する", "事項", 10),
        ] {
            predictor
                .context_frequencies
                .entry(ctx.to_string())
                .or_default()
                .insert(target.to_string(), sc);
        }
        predictor.expand_aliases();

        // (a) yaskkserv2 の五十音順 64 件上限で脱落していた個人頻出語「かいしゃ」が先頭に注入されること
        let upstream_kai = ["かい", "かい>", "かいあおやぎえき", "かいあかねぴ"];
        let comp_kai = predictor
            .complete_and_rank_midashi(&[] as &[&str], "かい", &upstream_kai, true)
            .expect("should augment kai completions");
        assert_eq!(comp_kai[0], "かいしゃ");
        assert!(comp_kai.contains(&"かいあおやぎえき"));

        // (b) 純カナの文脈語「レポート」(れぽーと) も先頭に昇格すること
        let upstream_repo = ["れぽー", "れぽーたー", "れぽーと"];
        let comp_repo = predictor
            .complete_and_rank_midashi(&[] as &[&str], "れぽー", &upstream_repo, true)
            .expect("should rank repo completions");
        assert_eq!(comp_repo[0], "れぽーと");

        #[cfg(target_os = "macos")]
        {
            // (c) yaskkserv2 で下位に埋もれていた文脈語「しんりん」(森林) が 1 位に昇格すること
            let upstream_shinri = [
                "しんり",
                "しんり>",
                "しんりがく",
                "しんりん",
            ];
            let comp_shinri = predictor
                .complete_and_rank_midashi(&[] as &[&str], "しんり", &upstream_shinri, true)
                .expect("should rank shinri completions");
            assert_eq!(comp_shinri[0], "しんりん");

            // (d) 直前文脈が「病院」（または「診る」「診」）のとき、2文字プレフィックス「しょ」で
            //     同一「診る」クラスタの「しょうじょう」(症状) が無関係な「しょうせつ」(小説) を抑えて第1候補になること
            let upstream_sho = ["しょ", "しょー", "しょうせつ", "しょうじょう"];
            let comp_sho_medical = predictor
                .complete_and_rank_midashi(&["病院"], "しょ", &upstream_sho, true)
                .expect("should rank sho with medical context");
            assert_eq!(comp_sho_medical[0], "しょうじょう");

            let comp_sho_verb = predictor
                .complete_and_rank_midashi(&["診"], "しょ", &upstream_sho, true)
                .expect("should rank sho with verb stem context");
            assert_eq!(comp_sho_verb[0], "しょうじょう");

            // (d2) 1文字文脈語「木」からも同一「伐る」クラスタの「しんりん」(森林) が文脈昇格すること
            let upstream_shin = ["しん", "しんぎ", "しんか"];
            let comp_shin_tree = predictor
                .complete_and_rank_midashi(&["木"], "しん", &upstream_shin, true)
                .expect("should inject shinrin from single-char tree context");
            assert_eq!(comp_shin_tree[0], "しんりん");

            // (e) 順方向連想: 直前文脈「確認」（「確認する」の語幹）のとき、「じ」の補完で「じこう」(事項) が第1候補になること
            let upstream_ji = ["じ", "じー", "じあ"];
            let comp_ji = predictor
                .complete_and_rank_midashi(&["確認"], "じ", &upstream_ji, true)
                .expect("should inject jikou from kakunin context");
            assert_eq!(comp_ji[0], "じこう");
        }
    }

    #[test]
    fn test_empty_and_zero_context_maps_normalization_and_multi_ctx_saturation() {
        let mut predictor = FrequencyPredictor::new(None);
        predictor
            .context_frequencies
            .insert("空マップ".to_string(), FxHashMap::default());
        predictor.context_frequencies.insert("ゼロのみ".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("候補".to_string(), 0);
            m
        });
        predictor
            .frequencies
            .insert("から".to_string(), FxHashMap::default());
        predictor.frequencies.insert("てすと".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("テスト".to_string(), 0);
            m
        });

        // 未正規化状態でも空マップを None として扱い、should_rank が過剰発火しないこと
        assert!(!predictor.has_context_rules("空マップ"));
        assert!(!predictor.should_rank(&["空マップ"], "ほげ"));
        assert!(!predictor.should_rank(&[] as &[&str], "から"));

        // 有効な正のスコアが存在しない場合は空・ゼロマップを置換してデフォルトプリセットを適用すること
        assert!(predictor.ensure_default_context_presets());
        assert!(!predictor.has_context_rules("空マップ"));
        assert!(!predictor.has_context_rules("ゼロのみ"));
        assert!(predictor.has_context_rules("肉"));
        // expand_aliases() により frequencies 側のスコア 0 エントリも除去されていること
        assert!(!predictor.should_rank(&[] as &[&str], "てすと"));

        // 手動設定で 0 エントリのみを入れて expand_aliases() を呼ぶと除去されること
        let mut p2 = FrequencyPredictor::new(None);
        p2.context_frequencies.insert("無".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("零".to_string(), 0);
            m
        });
        p2.expand_aliases();
        assert!(!p2.has_context_rules("無"));
        assert!(p2.context_frequencies.is_empty());

        // 複数文脈の u64::MAX 加算でもオーバーフローパニックせず context_matched が正しく判定されること
        p2.context_frequencies.insert("文脈A".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("標的".to_string(), u64::MAX);
            m
        });
        p2.context_frequencies.insert("文脈B".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("標的".to_string(), u64::MAX);
            m
        });
        p2.expand_aliases();
        assert!(p2.any_candidate_matches_context("文脈A", ["他", "標的;注釈"]));
        assert!(!p2.any_candidate_matches_context("文脈A", ["会議", "懐疑"]));

        let (ranked, _, matched) = p2.rank_candidates_borrowed_detailed(
            &["文脈A", "文脈B"],
            "てき",
            &["他", "標的"],
            false,
            None,
        );
        assert_eq!(ranked[0], "標的");
        assert!(matched);

        let (_, _, not_matched) = p2.rank_candidates_borrowed_detailed(
            &["文脈A"],
            "かいぎ",
            &["会議", "懐疑"],
            false,
            None,
        );
        assert!(!not_matched);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_morphological_compound_context_ranking_and_completion() {
        let mut predictor = FrequencyPredictor::new(None);
        predictor.merge_default_presets().unwrap();

        // 1. 「鶏むね肉」確定後 -> 形態素解析で右主辞「肉」に解決され、「切」が第1候補になること
        assert_eq!(predictor.resolve_context_key("鶏むね肉"), Some("肉"));
        let ranked_tori =
            predictor.rank_candidates_borrowed(&["鶏むね肉"], "きr", &["着", "切", "伐"], false);
        assert_eq!(ranked_tori[0], "切");

        // 2. 「腕時計」確定後 -> 右主辞「時計」に解決され、「指」が第1候補になること
        assert_eq!(predictor.resolve_context_key("腕時計"), Some("時計"));
        let ranked_watch =
            predictor.rank_candidates_borrowed(&["腕時計"], "さs", &["刺", "差", "指"], false);
        assert_eq!(ranked_watch[0], "指");

        // 3. 純カタカナ複合語「デジタルカメラ」確定後 -> 右主辞「カメラ」に解決され、「撮」が第1候補になること
        assert_eq!(
            predictor.resolve_context_key("デジタルカメラ"),
            Some("カメラ")
        );
        assert!(predictor.has_context_rules("デジタルカメラ"));
        let ranked_cam = predictor.rank_candidates_borrowed(
            &["デジタルカメラ"],
            "とr",
            &["取", "採", "撮"],
            false,
        );
        assert_eq!(ranked_cam[0], "撮");

        // 4. 連文節・助詞付きフレーズ「高速バスに」確定後 -> 主辞「バス」に解決され、「乗」が第1候補になること
        assert_eq!(predictor.resolve_context_key("高速バスに"), Some("バス"));
        let ranked_bus =
            predictor.rank_candidates_borrowed(&["高速バスに"], "のr", &["載", "乗"], false);
        assert_eq!(ranked_bus[0], "乗");

        // 5. 単一形態素の別義語（「皮肉」「克服」）では「肉」「服」へ誤発火しないこと
        assert_eq!(predictor.resolve_context_key("皮肉"), None);
        assert_eq!(predictor.resolve_context_key("克服"), None);
        let ranked_hiniku =
            predictor.rank_candidates_borrowed(&["皮肉"], "きr", &["着", "切", "伐"], false);
        assert_eq!(ranked_hiniku, vec!["着", "切", "伐"]);

        // 6. 複合語「市立病院」確定後の見出し補完（opcode 4）でも「病院」クラスタ連想が発火し「しょうじょう」が昇格すること
        assert_eq!(
            predictor.resolve_completion_context_key("市立病院"),
            Some("病院")
        );
        let comp = predictor
            .complete_and_rank_midashi(
                &["市立病院"],
                "しょ",
                &["しょ", "しょうせつ", "しょうじょう"],
                true,
            )
            .expect("should rank completion via morphological context");
        assert_eq!(comp[0], "しょうじょう");
    }

    #[test]
    fn test_rank_candidates_borrowed_cow_skips_sort_when_already_ordered() {
        let mut predictor = FrequencyPredictor::new(None);
        predictor.frequencies.insert("あい".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("愛".to_string(), 5);
            m.insert("相".to_string(), 2);
            m
        });
        predictor.context_frequencies.insert("肉".to_string(), {
            let mut m = FxHashMap::default();
            m.insert("切".to_string(), 10);
            m
        });
        predictor.expand_aliases();

        // 既にスコア広義単調減少（5 >= 2 >= 0）に並んでいる場合は None（ソート・再確保なし）を返すこと
        let (unchanged, _, matched) = predictor.rank_candidates_borrowed_cow(
            &[] as &[&str],
            "あい",
            &["愛", "相", "藍"],
            false,
            None,
        );
        assert!(unchanged.is_none());
        assert!(!matched);

        // 文脈一致かつ既に第1候補にある場合も None を返しつつ context_matched = true を維持すること
        let (unchanged_ctx, _, matched_ctx) = predictor.rank_candidates_borrowed_cow(
            &["肉"],
            "きr",
            &["切", "着", "伐"],
            false,
            None,
        );
        assert!(unchanged_ctx.is_none());
        assert!(matched_ctx);

        // 順序逆転がある場合は Some(整列済みVec) を返すこと
        let (reordered, _, matched_rev) = predictor.rank_candidates_borrowed_cow(
            &["肉"],
            "きr",
            &["着", "切", "伐"],
            false,
            None,
        );
        assert_eq!(reordered.as_deref(), Some(&["切", "着", "伐"][..]));
        assert!(matched_rev);
    }

    #[cfg(unix)]
    #[test]
    fn test_seed_file_rejects_symlinks_and_dangling_symlinks() {
        use std::os::unix::fs::symlink;
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let real_target = dir.path().join("target.json");
        fs::write(&real_target, b"{\"frequencies\":{},\"context_frequencies\":{}}").unwrap();

        let sym_seed = dir.path().join("sym-seed.json");
        symlink(&real_target, &sym_seed).unwrap();

        // シンボリックリンクの読込・上書き保存は両方とも拒否されること
        let mut p = FrequencyPredictor::new_unloaded(Some(sym_seed.clone()));
        assert!(p.load(&sym_seed).is_err());
        assert!(FrequencyPredictor::load_with_default_presets(Some(sym_seed.clone())).is_err());
        assert!(p.save().is_err());
        assert!(p.init_seed(true).is_err());

        // リンク先が存在しない壊れたシンボリックリンク（dangling symlink）でも誤って上書きせず拒否されること
        let dangling_seed = dir.path().join("dangling-seed.json");
        symlink(dir.path().join("nonexistent.json"), &dangling_seed).unwrap();
        let mut p_dangling = FrequencyPredictor::new_unloaded(Some(dangling_seed.clone()));
        assert!(p_dangling.init_seed(false).is_err());
        assert!(p_dangling.save().is_err());
    }

    #[test]
    fn test_import_from_skk_dict_if_changed_skips_redundant_writes() {
        use std::io::Write;
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let dict_path = dir.path().join("skk-jisyo.utf8");
        let seed_path = dir.path().join("seed.json");

        {
            let mut f = fs::File::create(&dict_path).unwrap();
            writeln!(f, ";; okuri-nasi entries.").unwrap();
            writeln!(f, "こうほ /候補/好捕/").unwrap();
        }

        // 1回目: seed ファイル未作成のため Ok(true) を返し保存する
        let mut p = FrequencyPredictor::new_unloaded(Some(seed_path.clone()));
        assert!(p.import_from_skk_dict_if_changed(&dict_path).unwrap());
        assert!(seed_path.exists());

        // 2回目: 同一辞書内容のため Ok(false) を返し再保存をスキップする
        let mut p2 = FrequencyPredictor::new_unloaded(Some(seed_path.clone()));
        assert!(!p2.import_from_skk_dict_if_changed(&dict_path).unwrap());

        // 3回目: 候補順が変化した場合は Ok(true) を返し更新する
        {
            let mut f = fs::File::create(&dict_path).unwrap();
            writeln!(f, ";; okuri-nasi entries.").unwrap();
            writeln!(f, "こうほ /好捕/候補/").unwrap();
        }
        let mut p3 = FrequencyPredictor::new_unloaded(Some(seed_path));
        assert!(p3.import_from_skk_dict_if_changed(&dict_path).unwrap());
        let map = p3.frequencies.get("こうほ").unwrap();
        assert_eq!(map.get("好捕").copied(), Some(2));
        assert_eq!(map.get("候補").copied(), Some(1));
    }
}
