use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tracing::{debug, warn};

use crate::encoding::decode_euc_response_to_utf8_scratch;
use crate::protocol::{Request, encode_request_wire};

const MAX_BACKEND_RESPONSE_BYTES: usize = 65536; // 64KB
const DEFAULT_MAX_POOL_SIZE: usize = 12;
const INITIAL_SCRATCH_CAPACITY: usize = 1024;
const MAX_RETAINED_SCRATCH_CAPACITY: usize = 16_384;
const SHRUNK_SCRATCH_CAPACITY: usize = 2_048;

#[derive(Debug)]
struct PooledConn {
    reader: BufReader<TcpStream>,
    scratch: Vec<u8>,
    decode_scratch: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpstreamEncoding {
    /// Request: UTF-8, Response: UTF-8
    Utf8,
    /// Request: EUC-JP, Response: UTF-8 (azoo-key-skkserv)
    EucJpRequestUtf8Response,
    /// Request: EUC-JP, Response: EUC-JP (yaskkserv2)
    EucJp,
}

#[derive(Debug, Clone)]
pub struct Backend {
    pub name: Arc<str>,
    pub addr: SocketAddr,
    pub encoding: UpstreamEncoding,
    pub timeout: Duration,
    pool: Arc<Mutex<Vec<PooledConn>>>,
    max_pool_size: usize,
}

#[derive(Debug, Error)]
pub enum BackendError {
    #[error("{backend}: connect failed: {source}")]
    Connect {
        backend: Arc<str>,
        source: std::io::Error,
    },
    #[error("{backend}: timed out after {timeout:?}")]
    Timeout {
        backend: Arc<str>,
        timeout: Duration,
    },
    #[error("{backend}: I/O error: {source}")]
    Io {
        backend: Arc<str>,
        source: std::io::Error,
    },
    #[error("{backend}: empty response")]
    EmptyResponse { backend: Arc<str> },
}

impl Backend {
    pub fn new(
        name: impl Into<Arc<str>>,
        addr: SocketAddr,
        encoding: UpstreamEncoding,
        timeout: Duration,
    ) -> Self {
        Self {
            name: name.into(),
            addr,
            encoding,
            timeout,
            pool: Arc::new(Mutex::new(Vec::with_capacity(DEFAULT_MAX_POOL_SIZE))),
            max_pool_size: DEFAULT_MAX_POOL_SIZE,
        }
    }

    /// 新規 TCP 接続を確立する
    async fn connect_fresh(&self) -> Result<PooledConn, BackendError> {
        match TcpStream::connect(self.addr).await {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                Ok(PooledConn {
                    reader: BufReader::new(stream),
                    scratch: Vec::with_capacity(INITIAL_SCRATCH_CAPACITY),
                    decode_scratch: String::with_capacity(INITIAL_SCRATCH_CAPACITY),
                })
            }
            Err(source) => Err(BackendError::Connect {
                backend: Arc::clone(&self.name),
                source,
            }),
        }
    }

    /// アイドル状態の接続をプールから取得するか、新規接続を作成する。
    /// 戻り値の bool はプール由来の再利用接続（true）か新規接続（false）かを示す。
    async fn acquire_conn(&self) -> Result<(PooledConn, bool), BackendError> {
        {
            let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(conn) = guard.pop() {
                return Ok((conn, true));
            }
        }
        self.connect_fresh().await.map(|c| (c, false))
    }

    /// 正常終了した接続をプールに返却する。
    /// BufReader に未読の余剰データが残っている場合は、次回以降の応答デシンクを防ぐため破棄する。
    async fn release_conn(&self, mut conn: PooledConn) {
        if !conn.reader.buffer().is_empty() {
            warn!(
                backend = %self.name,
                buffered = conn.reader.buffer().len(),
                "discarding connection with unread trailing bytes"
            );
            return;
        }
        conn.scratch.clear();
        if conn.scratch.capacity() > MAX_RETAINED_SCRATCH_CAPACITY {
            conn.scratch.shrink_to(SHRUNK_SCRATCH_CAPACITY);
        }
        conn.decode_scratch.clear();
        if conn.decode_scratch.capacity() > MAX_RETAINED_SCRATCH_CAPACITY {
            conn.decode_scratch.shrink_to(SHRUNK_SCRATCH_CAPACITY);
        }
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() < self.max_pool_size {
            guard.push(conn);
        }
    }

    /// 接続プールをクリアする
    pub async fn clear_pool(&self) {
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }

    pub async fn query(&self, request: &Request<'_>) -> Result<Vec<u8>, BackendError> {
        self.query_with_timeout(request, self.timeout).await
    }

    pub async fn query_with_timeout(
        &self,
        request: &Request<'_>,
        timeout_duration: Duration,
    ) -> Result<Vec<u8>, BackendError> {
        self.query_with_visitor(request, timeout_duration, |resp| resp.to_vec())
            .await
    }

    /// プール接続のスクラッチバッファを再利用してバックエンドへ照会し、
    /// UTF-8 化・改行終端済みの応答スライスをクロージャ `visitor` へ渡して任意の戻り値を得る。
    pub async fn query_with_visitor<R, F>(
        &self,
        request: &Request<'_>,
        timeout_duration: Duration,
        visitor: F,
    ) -> Result<R, BackendError>
    where
        F: FnOnce(&[u8]) -> R,
    {
        // EUC-JP リクエストを必要とするバックエンドは見出し語を EUC-JP にエンコード（128B 以下はスタック）
        let is_euc = matches!(
            self.encoding,
            UpstreamEncoding::EucJp | UpstreamEncoding::EucJpRequestUtf8Response
        );
        let wire = encode_request_wire(request, is_euc);
        debug!(
            backend = %self.name,
            addr = %self.addr,
            request_len = wire.len(),
            timeout_ms = timeout_duration.as_millis(),
            "query upstream"
        );

        let result = self.query_inner(&wire, timeout_duration).await;
        match result {
            Ok(mut conn) => {
                let (out, response_len) = match self.encoding {
                    UpstreamEncoding::Utf8 | UpstreamEncoding::EucJpRequestUtf8Response => {
                        if !conn.scratch.ends_with(b"\n") {
                            conn.scratch.push(b'\n');
                        }
                        let len = conn.scratch.len();
                        (visitor(&conn.scratch), len)
                    }
                    UpstreamEncoding::EucJp => {
                        let decoded = decode_euc_response_to_utf8_scratch(
                            &conn.scratch,
                            &mut conn.decode_scratch,
                        );
                        let len = decoded.len();
                        (visitor(decoded), len)
                    }
                };
                self.release_conn(conn).await;
                debug!(
                    backend = %self.name,
                    response_len,
                    "upstream ok"
                );
                Ok(out)
            }
            Err(err) => {
                warn!(backend = %self.name, error = %err, "upstream error");
                Err(err)
            }
        }
    }

    async fn query_inner(
        &self,
        wire: &[u8],
        timeout_duration: Duration,
    ) -> Result<PooledConn, BackendError> {
        let res = timeout(timeout_duration, async {
            let mut last_err = None;
            let mut force_fresh = false;
            for attempt in 0..2 {
                let (mut conn, from_pool) = if force_fresh {
                    (self.connect_fresh().await?, false)
                } else {
                    self.acquire_conn().await?
                };

                match self.exchange_once(&mut conn, wire, attempt).await {
                    Ok(()) => {
                        // 呼び出し元で visitor 評価後に release_conn へ返却する
                        return Ok(conn);
                    }
                    Err((err, false)) => return Err(err),
                    Err((err, true)) => {
                        if !from_pool {
                            // 最初から新規接続で失敗した場合は無駄な 2 回目リトライを行わず即返す
                            return Err(err);
                        }
                        // スリープや再起動でプール内の複数ソケットが同時に失効している可能性があるため、
                        // プールを一括破棄し、再試行は必ず新規接続で行う
                        self.clear_pool().await;
                        force_fresh = true;
                        last_err = Some(err);
                    }
                }
            }

            Err(last_err.unwrap_or_else(|| BackendError::EmptyResponse {
                backend: Arc::clone(&self.name),
            }))
        })
        .await;

        match res {
            Ok(inner) => inner,
            Err(_) => Err(BackendError::Timeout {
                backend: Arc::clone(&self.name),
                timeout: timeout_duration,
            }),
        }
    }

    async fn exchange_once(
        &self,
        conn: &mut PooledConn,
        wire: &[u8],
        attempt: usize,
    ) -> Result<(), (BackendError, bool)> {
        if let Err(source) = conn.reader.get_mut().write_all(wire).await {
            debug!(backend = %self.name, attempt, error = %source, "write failed on connection, resetting");
            return Err((
                BackendError::Io {
                    backend: Arc::clone(&self.name),
                    source,
                },
                true,
            ));
        }

        conn.scratch.clear();
        let mut take_reader = (&mut conn.reader).take(MAX_BACKEND_RESPONSE_BYTES as u64 + 1);
        match take_reader.read_until(b'\n', &mut conn.scratch).await {
            Ok(n) if n > 0 && !conn.scratch.is_empty() => {
                if conn.scratch.len() > MAX_BACKEND_RESPONSE_BYTES {
                    warn!(backend = %self.name, len = conn.scratch.len(), "backend response exceeds max bytes");
                    return Err((
                        BackendError::EmptyResponse {
                            backend: Arc::clone(&self.name),
                        },
                        false,
                    ));
                }
                if !conn.scratch.ends_with(b"\n") {
                    debug!(backend = %self.name, attempt, len = conn.scratch.len(), "backend response missing newline (EOF), resetting");
                    return Err((
                        BackendError::EmptyResponse {
                            backend: Arc::clone(&self.name),
                        },
                        true,
                    ));
                }
                // バックエンド応答内の NUL バイト混入を拒否（クライアントの CString 途中切断・汚染防止）
                if memchr::memchr(0, &conn.scratch).is_some() {
                    warn!(backend = %self.name, "backend response contains NUL byte, discarding");
                    return Err((
                        BackendError::EmptyResponse {
                            backend: Arc::clone(&self.name),
                        },
                        false,
                    ));
                }
                // CRLF で応答するバックエンドとの相互運用のため `\r\n` を `\n` に正規化
                if conn.scratch.ends_with(b"\r\n") {
                    let cr_pos = conn.scratch.len() - 2;
                    conn.scratch[cr_pos] = b'\n';
                    conn.scratch.pop();
                }
                Ok(())
            }
            Ok(_) => {
                debug!(backend = %self.name, attempt, "empty response on persistent connection, resetting");
                Err((
                    BackendError::EmptyResponse {
                        backend: Arc::clone(&self.name),
                    },
                    true,
                ))
            }
            Err(source) => {
                debug!(backend = %self.name, attempt, error = %source, "read error on connection, resetting");
                Err((
                    BackendError::Io {
                        backend: Arc::clone(&self.name),
                        source,
                    },
                    true,
                ))
            }
        }
    }
}
