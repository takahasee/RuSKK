use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hash, Hasher};
use std::sync::{Arc, Mutex};

/// ローカル専用の短い文字列キーに最適化した高速 64-bit 乗算ハッシャー（FxHash アルゴリズム）。
/// `unsafe` を一切使わず、標準 SipHash よりも短い見出し語・単語キーのハッシュ計算を高速化する。
#[derive(Default, Clone)]
pub struct FxHasher {
    hash: u64,
}

const FX_SEED: u64 = 0x517c_c1b7_2722_0a95;

impl FxHasher {
    #[inline]
    fn add_to_hash(&mut self, word: u64) {
        self.hash = (self.hash.rotate_left(5) ^ word).wrapping_mul(FX_SEED);
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        while bytes.len() >= 8 {
            let (chunk, rest) = bytes.split_at(8);
            let mut arr = [0u8; 8];
            arr.copy_from_slice(chunk);
            self.add_to_hash(u64::from_ne_bytes(arr));
            bytes = rest;
        }
        if bytes.len() >= 4 {
            let (chunk, rest) = bytes.split_at(4);
            let mut arr = [0u8; 4];
            arr.copy_from_slice(chunk);
            self.add_to_hash(u32::from_ne_bytes(arr) as u64);
            bytes = rest;
        }
        if bytes.len() >= 2 {
            let (chunk, rest) = bytes.split_at(2);
            let mut arr = [0u8; 2];
            arr.copy_from_slice(chunk);
            self.add_to_hash(u16::from_ne_bytes(arr) as u64);
            bytes = rest;
        }
        if let Some(&b) = bytes.first() {
            self.add_to_hash(b as u64);
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add_to_hash(i as u64);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add_to_hash(i as u64);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }
}

pub type FxBuildHasher = BuildHasherDefault<FxHasher>;
pub type FxHashMap<K, V> = HashMap<K, V, FxBuildHasher>;
pub type FxHashSet<T> = HashSet<T, FxBuildHasher>;

const NONE_IDX: u32 = u32::MAX;

struct LruNode<K, V> {
    key: K,
    value: V,
    prev: u32,
    next: u32,
}

/// 連続メモリ配列（Arena）と双方向インデックス連結リストによる $O(1)$ の真の LRU コア実装。
/// `unsafe` やポインタ操作を一切使用せず、満杯後はヒープ再確保ゼロで最古アクセス（LRU）スロットを再利用する。
pub(crate) struct LruCore<K, V> {
    capacity: usize,
    map: FxHashMap<K, u32>,
    nodes: Vec<LruNode<K, V>>,
    head: u32,
    tail: u32,
}

impl<K: Eq + Hash + Clone, V> LruCore<K, V> {
    pub(crate) fn new(capacity: usize) -> Self {
        let prealloc = capacity.min(1024);
        Self {
            capacity,
            map: FxHashMap::with_capacity_and_hasher(prealloc, FxBuildHasher::default()),
            nodes: Vec::with_capacity(prealloc),
            head: NONE_IDX,
            tail: NONE_IDX,
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.map.len()
    }

    pub(crate) fn clear(&mut self) {
        self.map.clear();
        self.nodes.clear();
        self.head = NONE_IDX;
        self.tail = NONE_IDX;
    }

    #[inline]
    pub(crate) fn get_borrowed<Q>(&mut self, query: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let idx = *self.map.get(query)?;
        self.move_to_head(idx);
        Some(&self.nodes[idx as usize].value)
    }

    #[inline]
    pub(crate) fn upsert_with<Q, F>(&mut self, query: &Q, value: V, make_key: F)
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
        F: FnOnce() -> K,
    {
        if self.capacity == 0 {
            return;
        }
        if let Some(&idx) = self.map.get(query) {
            self.nodes[idx as usize].value = value;
            self.move_to_head(idx);
            return;
        }
        let key = make_key();
        self.insert_absent(key, value);
    }

    fn insert_absent(&mut self, key: K, value: V) {
        if self.nodes.len() < self.capacity {
            let idx = self.nodes.len() as u32;
            self.nodes.push(LruNode {
                key: key.clone(),
                value,
                prev: NONE_IDX,
                next: NONE_IDX,
            });
            self.attach_head(idx);
            self.map.insert(key, idx);
        } else {
            // 最古アクセス（tail）スロットを O(1) で退去・再利用
            let evict_idx = self.tail;
            debug_assert_ne!(evict_idx, NONE_IDX);
            let old_key = std::mem::replace(&mut self.nodes[evict_idx as usize].key, key.clone());
            self.map.remove(&old_key);
            self.nodes[evict_idx as usize].value = value;
            self.move_to_head(evict_idx);
            self.map.insert(key, evict_idx);
        }
    }

    #[inline]
    fn move_to_head(&mut self, idx: u32) {
        if self.head == idx {
            return;
        }
        self.detach(idx);
        self.attach_head(idx);
    }

    #[inline]
    fn detach(&mut self, idx: u32) {
        let prev = self.nodes[idx as usize].prev;
        let next = self.nodes[idx as usize].next;
        if prev != NONE_IDX {
            self.nodes[prev as usize].next = next;
        } else {
            self.head = next;
        }
        if next != NONE_IDX {
            self.nodes[next as usize].prev = prev;
        } else {
            self.tail = prev;
        }
        self.nodes[idx as usize].prev = NONE_IDX;
        self.nodes[idx as usize].next = NONE_IDX;
    }

    #[inline]
    fn attach_head(&mut self, idx: u32) {
        self.nodes[idx as usize].prev = NONE_IDX;
        self.nodes[idx as usize].next = self.head;
        if self.head != NONE_IDX {
            self.nodes[self.head as usize].prev = idx;
        }
        self.head = idx;
        if self.tail == NONE_IDX {
            self.tail = idx;
        }
    }
}

/// 変換レスポンスのキャッシュエントリ
#[derive(Debug, Clone)]
pub struct CachedLookup {
    /// クライアントへ送信する完全なレスポンスバイト列（例: `1/切/着/伐/\n`）
    pub response: Arc<[u8]>,
    /// 直前確定文脈追跡用の第1候補（存在する場合）
    pub top_candidate: Option<Arc<str>>,
}

/// Strict Okuri（送りなし見出しに対する送りあり辞書プローブ）のキャッシュエントリ
#[derive(Debug, Clone)]
pub struct CachedOkuriProbe {
    pub stems: FxHashSet<String>,
    pub skeletons: FxHashSet<String>,
}

/// 変換・補完キャッシュのキー
/// 文脈連動候補昇格が有効な場合、直前確定単語によって候補順が変わるため
/// `(context, midashi)` のペアをキーとする。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookupKey {
    pub context: Option<String>,
    pub midashi: String,
}

impl LookupKey {
    #[inline]
    pub fn new(context: Option<&str>, midashi: &str) -> Self {
        Self {
            context: context.map(|s| s.to_string()),
            midashi: midashi.to_string(),
        }
    }
}

const NO_CTX_LEN: u32 = u32::MAX;

/// キャッシュ内部格納用のコンパクト単一バッファキー。
/// `(Option<String>, String)` の個別ヒープ確保を 1 本の連続 `Box<str>` に統合し、
/// キャッシュミス挿入時のアロケーション回数削減と CPU キャッシュ局所性を両立する。
#[derive(Debug, Clone)]
struct CompactLookupKey {
    buf: Box<str>,
    ctx_len: u32,
}

impl CompactLookupKey {
    #[inline]
    fn new(context: Option<&str>, midashi: &str) -> Self {
        match context {
            None => Self {
                buf: midashi.into(),
                ctx_len: NO_CTX_LEN,
            },
            Some(ctx) => {
                let mut combined = String::with_capacity(ctx.len() + midashi.len());
                combined.push_str(ctx);
                combined.push_str(midashi);
                Self {
                    buf: combined.into_boxed_str(),
                    ctx_len: ctx.len() as u32,
                }
            }
        }
    }

    #[inline]
    fn as_pair(&self) -> (Option<&str>, &str) {
        if self.ctx_len == NO_CTX_LEN {
            (None, &self.buf)
        } else {
            let split = self.ctx_len as usize;
            (Some(&self.buf[..split]), &self.buf[split..])
        }
    }
}

impl PartialEq for CompactLookupKey {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_pair() == other.as_pair()
    }
}

impl Eq for CompactLookupKey {}

impl Hash for CompactLookupKey {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_pair().hash(state);
    }
}

/// キャッシュ検索時に `String` をヒープ確保せず `(Option<&str>, &str)` で照合するためのトレイト
trait LookupKeyRef {
    fn key_pair(&self) -> (Option<&str>, &str);
}

impl LookupKeyRef for LookupKey {
    #[inline]
    fn key_pair(&self) -> (Option<&str>, &str) {
        (self.context.as_deref(), self.midashi.as_str())
    }
}

impl LookupKeyRef for CompactLookupKey {
    #[inline]
    fn key_pair(&self) -> (Option<&str>, &str) {
        self.as_pair()
    }
}

impl LookupKeyRef for (Option<&str>, &str) {
    #[inline]
    fn key_pair(&self) -> (Option<&str>, &str) {
        (self.0, self.1)
    }
}

impl PartialEq for dyn LookupKeyRef + '_ {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.key_pair() == other.key_pair()
    }
}

impl Eq for dyn LookupKeyRef + '_ {}

impl Hash for dyn LookupKeyRef + '_ {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key_pair().hash(state);
    }
}

impl Hash for LookupKey {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key_pair().hash(state);
    }
}

impl<'a> Borrow<dyn LookupKeyRef + 'a> for Arc<CompactLookupKey> {
    #[inline]
    fn borrow(&self) -> &(dyn LookupKeyRef + 'a) {
        self.as_ref()
    }
}

/// スレッドセーフかつ高スループットなバウンデッド（容量制限付き）真の LRU キャッシュ群。
/// - `lookup`: 通常変換（opcode 1）レスポンスキャッシュ
/// - `completion`: 見出し語補完（opcode 4）レスポンスキャッシュ
/// - `okuri_probe`: Strict Okuri 用の送りあり語幹プローブキャッシュ
///
/// `clear()` 呼び出し（SIGHUP リロード時）ですべて一括消去され、辞書更新と完全同期する。
pub struct LookupCache {
    lookup: Mutex<LruCore<Arc<CompactLookupKey>, CachedLookup>>,
    completion: Mutex<LruCore<Arc<CompactLookupKey>, Arc<[u8]>>>,
    okuri_probe: Mutex<LruCore<Arc<str>, Option<Arc<CachedOkuriProbe>>>>,
}

impl LookupCache {
    pub const DEFAULT_CAPACITY: usize = 4_096;
    pub const DEFAULT_COMPLETION_CAPACITY: usize = 1_024;
    pub const DEFAULT_OKURI_PROBE_CAPACITY: usize = 2_048;
    /// キャッシュメモリ枯渇（DoS）防止用の 1 エントリあたり最大キー長（バイト）
    pub const MAX_CACHEABLE_KEY_BYTES: usize = 256;
    /// キャッシュメモリ枯渇（DoS）防止用の 1 エントリあたり最大レスポンス長（バイト）
    pub const MAX_CACHEABLE_RESPONSE_BYTES: usize = 16_384;

    pub fn new(capacity: usize) -> Self {
        let sub_cap = if capacity == 0 { 0 } else { Self::DEFAULT_COMPLETION_CAPACITY };
        let probe_cap = if capacity == 0 { 0 } else { Self::DEFAULT_OKURI_PROBE_CAPACITY };
        Self {
            lookup: Mutex::new(LruCore::new(capacity)),
            completion: Mutex::new(LruCore::new(sub_cap)),
            okuri_probe: Mutex::new(LruCore::new(probe_cap)),
        }
    }

    #[inline]
    fn is_cacheable(context: Option<&str>, midashi: &str, response_len: usize) -> bool {
        let key_bytes = context.map_or(0, str::len).saturating_add(midashi.len());
        key_bytes <= Self::MAX_CACHEABLE_KEY_BYTES
            && response_len <= Self::MAX_CACHEABLE_RESPONSE_BYTES
    }

    /// 借用スライスのみで変換キャッシュエントリを取得し、LRU 順序を最新へ昇格する（ゼロアロケーション）
    pub fn get_by_ref(&self, context: Option<&str>, midashi: &str) -> Option<CachedLookup> {
        let key_bytes = context.map_or(0, str::len).saturating_add(midashi.len());
        if key_bytes > Self::MAX_CACHEABLE_KEY_BYTES {
            return None;
        }
        let mut guard = self.lookup.lock().unwrap_or_else(|e| e.into_inner());
        let key_ref: &(dyn LookupKeyRef + '_) = &(context, midashi);
        guard.get_borrowed(key_ref).cloned()
    }

    /// キャッシュからエントリを取得する
    pub fn get(&self, key: &LookupKey) -> Option<CachedLookup> {
        self.get_by_ref(key.context.as_deref(), &key.midashi)
    }

    /// キャッシュにエントリを挿入する
    pub fn insert(&self, key: LookupKey, value: CachedLookup) {
        self.insert_by_ref(key.context.as_deref(), &key.midashi, value);
    }

    /// 借用キーで変換キャッシュにエントリを挿入する（既存キー上書き時はヒープ確保ゼロ）
    pub fn insert_by_ref(&self, context: Option<&str>, midashi: &str, value: CachedLookup) {
        if !Self::is_cacheable(context, midashi, value.response.len()) {
            return;
        }
        let mut guard = self.lookup.lock().unwrap_or_else(|e| e.into_inner());
        let key_ref: &(dyn LookupKeyRef + '_) = &(context, midashi);
        guard.upsert_with(key_ref, value, || {
            Arc::new(CompactLookupKey::new(context, midashi))
        });
    }

    /// 借用スライスのみで補完（opcode 4）キャッシュを取得し、LRU 順序を最新へ昇格する
    pub fn get_completion_by_ref(
        &self,
        context: Option<&str>,
        prefix: &str,
    ) -> Option<Arc<[u8]>> {
        let key_bytes = context.map_or(0, str::len).saturating_add(prefix.len());
        if key_bytes > Self::MAX_CACHEABLE_KEY_BYTES {
            return None;
        }
        let mut guard = self.completion.lock().unwrap_or_else(|e| e.into_inner());
        let key_ref: &(dyn LookupKeyRef + '_) = &(context, prefix);
        guard.get_borrowed(key_ref).cloned()
    }

    /// 借用キーで補完（opcode 4）キャッシュへ挿入する
    pub fn insert_completion_by_ref(
        &self,
        context: Option<&str>,
        prefix: &str,
        response: Arc<[u8]>,
    ) {
        if !Self::is_cacheable(context, prefix, response.len()) {
            return;
        }
        let mut guard = self.completion.lock().unwrap_or_else(|e| e.into_inner());
        let key_ref: &(dyn LookupKeyRef + '_) = &(context, prefix);
        guard.upsert_with(key_ref, response, || {
            Arc::new(CompactLookupKey::new(context, prefix))
        });
    }

    /// Strict Okuri の送りあり見出しプローブ結果キャッシュを取得する。
    /// `Some(Some(probe))` = 送りあり語幹あり、`Some(None)` = 送りありエントリ不在、`None` = 未キャッシュ。
    pub fn get_okuri_probe(&self, ari_midashi: &str) -> Option<Option<Arc<CachedOkuriProbe>>> {
        if ari_midashi.len() > Self::MAX_CACHEABLE_KEY_BYTES {
            return None;
        }
        let mut guard = self.okuri_probe.lock().unwrap_or_else(|e| e.into_inner());
        guard.get_borrowed(ari_midashi).cloned()
    }

    /// Strict Okuri の送りあり見出しプローブ結果をキャッシュへ挿入する
    pub fn insert_okuri_probe(&self, ari_midashi: &str, probe: Option<Arc<CachedOkuriProbe>>) {
        if ari_midashi.len() > Self::MAX_CACHEABLE_KEY_BYTES {
            return;
        }
        let mut guard = self.okuri_probe.lock().unwrap_or_else(|e| e.into_inner());
        guard.upsert_with(ari_midashi, probe, || Arc::from(ari_midashi));
    }

    /// SIGHUP リロード時やユーザー辞書更新時に全キャッシュを一括消去する
    pub fn clear(&self) {
        self.lookup.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.completion
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.okuri_probe
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// 現在の変換キャッシュエントリ数を取得する
    pub fn len(&self) -> usize {
        self.lookup.lock().map(|g| g.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for LookupCache {
    fn default() -> Self {
        Self::new(Self::DEFAULT_CAPACITY)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lookup_cache_true_lru_and_context_separation() {
        let cache = LookupCache::new(3);

        let k1 = LookupKey::new(None, "きr");
        let v1 = CachedLookup {
            response: Arc::from("1/切/着/\n".as_bytes()),
            top_candidate: Some(Arc::from("切")),
        };

        let k2 = LookupKey::new(Some("服"), "きr");
        let v2 = CachedLookup {
            response: Arc::from("1/着/切/\n".as_bytes()),
            top_candidate: Some(Arc::from("着")),
        };

        cache.insert(k1.clone(), v1.clone());
        cache.insert(k2.clone(), v2.clone());

        assert_eq!(cache.get(&k1).unwrap().top_candidate.as_deref(), Some("切"));
        assert_eq!(cache.get(&k2).unwrap().top_candidate.as_deref(), Some("着"));
        assert_eq!(
            cache.get_by_ref(Some("服"), "きr").unwrap().response.as_ref(),
            "1/着/切/\n".as_bytes()
        );

        // 既存キー更新でエントリ数が増えないこと
        let v2_updated = CachedLookup {
            response: Arc::from("1/着/切/伐/\n".as_bytes()),
            top_candidate: Some(Arc::from("着")),
        };
        cache.insert(k2.clone(), v2_updated);
        assert_eq!(cache.len(), 2);
        assert_eq!(
            cache.get_by_ref(Some("服"), "きr").unwrap().response.as_ref(),
            "1/着/切/伐/\n".as_bytes()
        );

        // 3件目を追加（現在のLRU順: k1(古) -> k2 -> k3(新)）
        let k3 = LookupKey::new(None, "にほん");
        cache.insert(k3.clone(), v1.clone());
        assert_eq!(cache.len(), 3);

        // k1 にアクセスして MRU（最新）へ昇格させる（LRU順: k2(最古) -> k3 -> k1(最新)）
        assert!(cache.get(&k1).is_some());

        // 4件目追加で、FIFO ではなく真の最古アクセスである k2 が退去され、頻出の k1 が生き残ること！
        let k4 = LookupKey::new(None, "とうきょう");
        cache.insert(k4.clone(), v1.clone());
        assert_eq!(cache.len(), 3);
        assert!(cache.get(&k1).is_some(), "frequently accessed k1 must survive LRU eviction");
        assert!(cache.get(&k2).is_none(), "least recently used k2 must be evicted");
        assert!(cache.get(&k3).is_some());

        // 補完キャッシュ・送りプローブキャッシュも動作し、clear() で一括消去されること
        cache.insert_completion_by_ref(Some("病院"), "しょ", Arc::from("1/しょうじょう/\n".as_bytes()));
        assert_eq!(
            cache.get_completion_by_ref(Some("病院"), "しょ").unwrap().as_ref(),
            "1/しょうじょう/\n".as_bytes()
        );
        cache.insert_okuri_probe("おおもr", None);
        assert!(matches!(cache.get_okuri_probe("おおもr"), Some(None)));

        // clear テスト
        cache.clear();
        assert_eq!(cache.len(), 0);
        assert!(cache.get(&k1).is_none());
        assert!(cache.get_completion_by_ref(Some("病院"), "しょ").is_none());
        assert!(cache.get_okuri_probe("おおもr").is_none());

        // capacity == 0 では挿入されないこと
        let zero_cache = LookupCache::new(0);
        zero_cache.insert(k1.clone(), v1.clone());
        assert_eq!(zero_cache.len(), 0);
        assert!(zero_cache.get(&k1).is_none());

        // insert_by_ref の新規挿入および既存上書きテスト
        let ref_cache = LookupCache::new(2);
        ref_cache.insert_by_ref(Some("肉"), "きr", v1);
        assert_eq!(ref_cache.len(), 1);
        assert_eq!(
            ref_cache.get_by_ref(Some("肉"), "きr").unwrap().top_candidate.as_deref(),
            Some("切")
        );
        ref_cache.insert_by_ref(
            Some("肉"),
            "きr",
            CachedLookup {
                response: Arc::from("1/切/伐/\n".as_bytes()),
                top_candidate: Some(Arc::from("切")),
            },
        );
        assert_eq!(ref_cache.len(), 1);
        assert_eq!(
            ref_cache.get_by_ref(Some("肉"), "きr").unwrap().response.as_ref(),
            "1/切/伐/\n".as_bytes()
        );

        // キャッシュサイズ上限（メモリ枯渇 DoS 防止）の検証
        let oversized_key = "あ".repeat(100); // 300 bytes > MAX_CACHEABLE_KEY_BYTES (256)
        ref_cache.insert_by_ref(
            None,
            &oversized_key,
            CachedLookup {
                response: Arc::from("1/候補/\n".as_bytes()),
                top_candidate: None,
            },
        );
        assert!(ref_cache.get_by_ref(None, &oversized_key).is_none());

        let oversized_resp = vec![b'a'; LookupCache::MAX_CACHEABLE_RESPONSE_BYTES + 1];
        ref_cache.insert_by_ref(
            None,
            "きょだい",
            CachedLookup {
                response: Arc::from(oversized_resp),
                top_candidate: None,
            },
        );
        assert!(ref_cache.get_by_ref(None, "きょだい").is_none());
    }
}
