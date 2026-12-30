use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use ruskkserv::backend::{Backend, UpstreamEncoding};
use ruskkserv::config::BackendOrder;
use ruskkserv::frequency::{FrequencyPredictor, SharedPredictor};
use ruskkserv::proxy::Proxy;

/// seed データの単語頻度（frequencies）に基づいて候補が並び替えられることをテストする。
/// upstream は常に「切る/着る」の順で返すが、seed データの単語頻度により
/// 「着る」が第1候補に昇格することを検証する。
#[tokio::test]
async fn test_proxy_ranks_by_seed_frequency() {
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();

    let upstream_handle = tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = upstream_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let req = &buf[..n];
                        if req.starts_with(b"1KiRu") || req.starts_with(b"1kiru") {
                            // upstream は常に「切る」が第1候補
                            let _ = stream.write_all("1/切る/着る/\n".as_bytes()).await;
                        } else {
                            let _ = stream.write_all(b"4\n").await;
                        }
                    }
                });
            }
        }
    });

    // seed データの単語頻度を手動設定（~/.ruskkserv-frequency.json に相当）
    let mut predictor = FrequencyPredictor::new(None);
    predictor.frequencies.insert("KiRu".to_string(), {
        let mut m = HashMap::default();
        m.insert("着る".to_string(), 10);
        m
    });
    predictor.expand_aliases();

    let shared_predictor: SharedPredictor = Arc::new(RwLock::new(predictor));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "mock-primary-down",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(50),
        ),
        yaskkserv2: Backend::new(
            "mock-fallback",
            upstream_addr,
            UpstreamEncoding::Utf8,
            Duration::from_secs(1),
        ),
        backend_order: BackendOrder::AzookeyFirst,
        predictor: shared_predictor.clone(),
        lookup_cache: Default::default(),
        okuri_expansion: false,
        context_ranking: false,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    // upstream は通常「切る」が第1候補だが、
    // seed データに単語頻度「着る」= 10 が定義されているため、
    // 「着る」が第1候補に昇格する！
    client.write_all(b"1KiRu \n").await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    let resp = String::from_utf8_lossy(&buf[..n]);
    assert_eq!(resp, "1/着る/切る/\n");

    drop(client);
    proxy_handle.abort();
    upstream_handle.abort();
}

/// Lookup のレスポンスが正しく返ること（プロキシの基本動作）をテストする。
#[tokio::test]
async fn test_proxy_basic_lookup_passthrough() {
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();

    let upstream_handle = tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = upstream_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let req = &buf[..n];
                        if req.starts_with(b"1kiru") {
                            let _ = stream.write_all("1/切る/着る/\n".as_bytes()).await;
                        } else if req.starts_with(b"1fuku") {
                            let _ = stream.write_all("1/服/\n".as_bytes()).await;
                        } else {
                            let _ = stream.write_all(b"4\n").await;
                        }
                    }
                });
            }
        }
    });

    let predictor = FrequencyPredictor::new(None);
    let shared_predictor: SharedPredictor = Arc::new(RwLock::new(predictor));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "primary",
            upstream_addr,
            UpstreamEncoding::Utf8,
            Duration::from_secs(1),
        ),
        yaskkserv2: Backend::new(
            "fallback",
            upstream_addr,
            UpstreamEncoding::Utf8,
            Duration::from_secs(1),
        ),
        backend_order: BackendOrder::AzookeyFirst,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: false,
        context_ranking: false,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    // 通常の Lookup が正しく通過すること
    client.write_all(b"1fuku \n").await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    let resp = String::from_utf8_lossy(&buf[..n]);
    assert_eq!(resp, "1/服/\n");

    client.write_all(b"1kiru \n").await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    let resp = String::from_utf8_lossy(&buf[..n]);
    assert_eq!(resp, "1/切る/着る/\n");

    // 見つからない場合
    client.write_all(b"1zzz \n").await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    let resp = String::from_utf8_lossy(&buf[..n]);
    assert_eq!(resp, "4\n");

    drop(client);
    proxy_handle.abort();
    upstream_handle.abort();
}

/// 補完リクエスト（4ki ）が upstream に照会され、
/// 補完結果（1/kiru/kiku/\n）がクライアントに返却されることを検証するテスト。
#[tokio::test]
async fn test_proxy_forwards_completion() {
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();

    let upstream_handle = tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = upstream_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let req = &buf[..n];
                        if req.starts_with(b"4ki") {
                            let _ = stream.write_all("1/kiru/kiku/\n".as_bytes()).await;
                        } else {
                            let _ = stream.write_all(b"4\n").await;
                        }
                    }
                });
            }
        }
    });

    let predictor = FrequencyPredictor::new(None);
    let shared_predictor: SharedPredictor = Arc::new(RwLock::new(predictor));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "primary",
            upstream_addr,
            UpstreamEncoding::Utf8,
            Duration::from_secs(1),
        ),
        yaskkserv2: Backend::new(
            "fallback",
            upstream_addr,
            UpstreamEncoding::Utf8,
            Duration::from_secs(1),
        ),
        backend_order: BackendOrder::AzookeyFirst,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: false,
        context_ranking: false,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    client.write_all(b"4ki \n").await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    let resp = String::from_utf8_lossy(&buf[..n]);
    assert_eq!(
        resp, "1/kiru/kiku/\n",
        "upstream からの補完候補が返却されること"
    );

    drop(client);
    proxy_handle.abort();
    upstream_handle.abort();
}

/// ユーザーが Space を押した時、1文字見出し（「き」等）でも
/// 初回から素直に変換候補が返ることを検証するテスト。
#[tokio::test]
async fn test_proxy_single_char_lookup_works_immediately() {
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();

    let upstream_handle = tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = upstream_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let req = &buf[..n];
                        if req.starts_with("1き ".as_bytes()) {
                            let _ = stream.write_all("1/木/気/\n".as_bytes()).await;
                        } else {
                            let _ = stream.write_all(b"4\n").await;
                        }
                    }
                });
            }
        }
    });

    let predictor = FrequencyPredictor::new(None);
    let shared_predictor: SharedPredictor = Arc::new(RwLock::new(predictor));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "primary",
            upstream_addr,
            UpstreamEncoding::Utf8,
            Duration::from_secs(1),
        ),
        yaskkserv2: Backend::new(
            "fallback",
            upstream_addr,
            UpstreamEncoding::Utf8,
            Duration::from_secs(1),
        ),
        backend_order: BackendOrder::AzookeyFirst,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: false,
        context_ranking: false,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    // ユーザーが Space キーを押して「き」を漢字に変換しようとした場合
    // 初回から通常変換として正規の候補が返る！
    client.write_all("1き \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    let resp = String::from_utf8_lossy(&buf[..n]);
    assert_eq!(resp, "1/木/気/\n", "1文字見出しでも初回から候補が返る");

    drop(client);
    proxy_handle.abort();
    upstream_handle.abort();
}

/// 送りあり見出し（例: "かk"）を平仮名活用形（"かく"）に復元し、
/// azooKey から返った動詞候補から語幹（単漢字）を抽出して返すことを検証するテスト。
#[tokio::test]
async fn test_proxy_okuri_expansion_resolves_verb() {
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();

    let upstream_handle = tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = upstream_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let req = &buf[..n];
                        // 復元された平仮名活用形 "かく" を受け取った場合
                        if req.starts_with("1かく ".as_bytes()) {
                            let _ = stream.write_all("1/書く/各/描く/辛く/\n".as_bytes()).await;
                        } else {
                            let _ = stream.write_all(b"4\n").await;
                        }
                    }
                });
            }
        }
    });

    let predictor = FrequencyPredictor::new(None);
    let shared_predictor: SharedPredictor = Arc::new(RwLock::new(predictor));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "azookey-mock",
            upstream_addr,
            UpstreamEncoding::Utf8,
            Duration::from_secs(1),
        ),
        yaskkserv2: Backend::new(
            "fallback-down",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(50),
        ),
        backend_order: BackendOrder::AzookeyFirst,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: true, // 送り復元有効
        context_ranking: false,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    // クライアントが SKK送りあり "1かk " を送信
    client.write_all("1かk \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    let resp = String::from_utf8_lossy(&buf[..n]);

    // 名詞 "各" は除外され、動詞 "書", "描", "辛" の語幹（単漢字）が返る！
    assert_eq!(resp, "1/書/描/辛/\n");

    drop(client);
    proxy_handle.abort();
    upstream_handle.abort();
}

/// 複合語送りあり見出し（"交ぜGk", "まぜがk"）から、
/// アップストリーム照会を経て "交ぜ書", "交ぜ書き" が返ることを検証するテスト。
#[tokio::test]
async fn test_proxy_okuri_expansion_resolves_compound_mazegaki() {
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();

    let upstream_handle = tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = upstream_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let req = &buf[..n];
                        // 復元された "交ぜがき" または "まぜがき" に対するモックレスポンス
                        if req.starts_with("1交ぜがき ".as_bytes()) {
                            let _ = stream.write_all("1/交ぜ書き/交ぜ餓鬼/\n".as_bytes()).await;
                        } else if req.starts_with("1まぜがき ".as_bytes()) {
                            let _ = stream.write_all("1/混ぜ書き/交ぜ書き/\n".as_bytes()).await;
                        } else {
                            let _ = stream.write_all(b"4\n").await;
                        }
                    }
                });
            }
        }
    });

    let predictor = FrequencyPredictor::new(None);
    let shared_predictor: SharedPredictor = Arc::new(RwLock::new(predictor));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "azookey-mock",
            upstream_addr,
            UpstreamEncoding::Utf8,
            Duration::from_secs(1),
        ),
        yaskkserv2: Backend::new(
            "fallback-down",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(50),
        ),
        backend_order: BackendOrder::AzookeyFirst,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: true,
        context_ranking: false,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    // 1. 大文字送りあり "1交ぜGk " -> 語幹 "交ぜ書" が返る（macSKK で送り仮名「き」が付与され「交ぜ書き」になる）
    client.write_all("1交ぜGk \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    let resp = String::from_utf8_lossy(&buf[..n]);
    assert!(resp.starts_with("1/交ぜ書/"), "unexpected resp: {}", resp);

    // 1b. 大文字ローマ字送りあり "1交ぜGak " -> 語幹 "交ぜ書" が返る
    client.write_all("1交ぜGak \n".as_bytes()).await.unwrap();
    let n1b = client.read(&mut buf).await.unwrap();
    let resp1b = String::from_utf8_lossy(&buf[..n1b]);
    assert!(
        resp1b.starts_with("1/交ぜ書/"),
        "unexpected resp1b: {}",
        resp1b
    );

    // 2. 平仮名送りあり複合語 "1まぜがk " -> 語幹 "混ぜ書", "交ぜ書" が返る
    client.write_all("1まぜがk \n".as_bytes()).await.unwrap();
    let n2 = client.read(&mut buf).await.unwrap();
    let resp2 = String::from_utf8_lossy(&buf[..n2]);
    assert!(
        resp2.starts_with("1/混ぜ書/"),
        "unexpected resp2: {}",
        resp2
    );

    drop(client);
    proxy_handle.abort();
    upstream_handle.abort();
}

/// 複合語の送りあり見出し（例: "ToiawaS ->e" -> "といあわs"）で、
/// 下一段・名詞形 "といあわせ" が照会され、語幹 "問い合わ", "問合" が返ることを検証する結合テスト。
#[tokio::test]
async fn test_proxy_okuri_expansion_resolves_compound_toiawase() {
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();

    let upstream_handle = tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = upstream_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let req = &buf[..n];
                        // 複合語として優先展開された "といあわす", "といあわせ" に対する upstream レスポンス
                        if req.starts_with("1といあわす ".as_bytes()) {
                            let _ = stream.write_all("1/問い合わす/\n".as_bytes()).await;
                        } else if req.starts_with("1といあわせ ".as_bytes()) {
                            let _ = stream
                                .write_all("1/問い合わせ/問合せ/問い合せ/問合わせ/\n".as_bytes())
                                .await;
                        } else {
                            let _ = stream.write_all(b"4\n").await;
                        }
                    }
                });
            }
        }
    });

    let predictor = FrequencyPredictor::new(None);
    let shared_predictor: SharedPredictor = Arc::new(RwLock::new(predictor));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "azookey-mock",
            upstream_addr,
            UpstreamEncoding::Utf8,
            Duration::from_secs(1),
        ),
        yaskkserv2: Backend::new(
            "fallback-down",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(50),
        ),
        backend_order: BackendOrder::AzookeyFirst,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: true,
        context_ranking: false,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    // "1といあわs " -> 終止形・下一段形からマージされ、語幹 "問い合わ", "問合" が返る
    // （macSKK で送り仮名「せ」が付加されると「問い合わせ」「問合せ」になる）
    client.write_all("1といあわs \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    let resp = String::from_utf8_lossy(&buf[..n]);
    assert!(resp.contains("/問合/"), "expected '問合' in resp: {}", resp);
    assert!(
        resp.contains("/問い合わ/"),
        "expected '問い合わ' in resp: {}",
        resp
    );

    drop(client);
    proxy_handle.abort();
    upstream_handle.abort();
}

/// 複合語五段動詞（例: "KakiokoS ->i" -> "かきおこs"）で、
/// 終止形 "かきおこす" 由来の「書起こ」と連用形 "かきおこし" がマージされて返ることを検証する結合テスト。
#[tokio::test]
async fn test_proxy_okuri_expansion_resolves_compound_kakiokosi() {
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();

    let upstream_handle = tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = upstream_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let req = &buf[..n];
                        if req.starts_with("1かきおこす ".as_bytes()) {
                            let _ = stream
                                .write_all("1/書き起こす/書き起す/書起こす/\n".as_bytes())
                                .await;
                        } else if req.starts_with("1かきおこし ".as_bytes()) {
                            let _ = stream
                                .write_all("1/書き起こし/掻き起し/\n".as_bytes())
                                .await;
                        } else {
                            let _ = stream.write_all(b"4\n").await;
                        }
                    }
                });
            }
        }
    });

    let predictor = FrequencyPredictor::new(None);
    let shared_predictor: SharedPredictor = Arc::new(RwLock::new(predictor));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "azookey-mock",
            upstream_addr,
            UpstreamEncoding::Utf8,
            Duration::from_secs(1),
        ),
        yaskkserv2: Backend::new(
            "fallback-down",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(50),
        ),
        backend_order: BackendOrder::AzookeyFirst,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: true,
        context_ranking: false,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    // "1かきおこs " -> 終止形由来の "書起こ" も連用形由来の "掻き起" もマージされて返る
    client.write_all("1かきおこs \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    let resp = String::from_utf8_lossy(&buf[..n]);
    assert!(
        resp.contains("/書き起こ/"),
        "expected '書き起こ' in resp: {}",
        resp
    );
    assert!(
        resp.contains("/書起こ/"),
        "expected '書起こ' in resp: {}",
        resp
    );
    assert!(
        resp.contains("/掻き起/"),
        "expected '掻き起' in resp: {}",
        resp
    );

    drop(client);
    proxy_handle.abort();
    upstream_handle.abort();
}

/// 複合語下一段動詞（例: "NeaG ->e" -> "ねあg"）で、
/// 下一段 "ねあげ" 由来の「値上」が第1候補として返ることを検証する結合テスト。
#[tokio::test]
async fn test_proxy_okuri_expansion_resolves_compound_neage() {
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();

    let upstream_handle = tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = upstream_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let req = &buf[..n];
                        if req.starts_with("1ねあげ ".as_bytes()) {
                            let _ = stream.write_all("1/値上げ/値上/\n".as_bytes()).await;
                        } else if req.starts_with("1ねあぐ ".as_bytes()) {
                            let _ = stream.write_all("1/寝あぐ/寝アグ/\n".as_bytes()).await;
                        } else {
                            let _ = stream.write_all(b"4\n").await;
                        }
                    }
                });
            }
        }
    });

    let predictor = FrequencyPredictor::new(None);
    let shared_predictor: SharedPredictor = Arc::new(RwLock::new(predictor));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "azookey-mock",
            upstream_addr,
            UpstreamEncoding::Utf8,
            Duration::from_secs(1),
        ),
        yaskkserv2: Backend::new(
            "fallback-down",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(50),
        ),
        backend_order: BackendOrder::AzookeyFirst,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: true,
        context_ranking: false,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    client.write_all("1ねあg \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    let resp = String::from_utf8_lossy(&buf[..n]);
    assert!(
        resp.starts_with("1/値上/"),
        "expected '値上' as top candidate, got: {}",
        resp
    );

    drop(client);
    proxy_handle.abort();
    upstream_handle.abort();
}

/// 送り復元が無効（okuri_expansion: false）のときは、
/// 従来通り元の見出し語（"かk"）がそのまま照会されることを検証するテスト。
#[tokio::test]
async fn test_proxy_okuri_expansion_disabled_fallback() {
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();

    let upstream_handle = tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = upstream_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let req = &buf[..n];
                        // 復元されず元の "かk" のまま照会される
                        if req.starts_with("1かk ".as_bytes()) {
                            let _ = stream.write_all("1/化/家/書/\n".as_bytes()).await;
                        } else {
                            let _ = stream.write_all(b"4\n").await;
                        }
                    }
                });
            }
        }
    });

    let predictor = FrequencyPredictor::new(None);
    let shared_predictor: SharedPredictor = Arc::new(RwLock::new(predictor));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "azookey-mock",
            upstream_addr,
            UpstreamEncoding::Utf8,
            Duration::from_secs(1),
        ),
        yaskkserv2: Backend::new(
            "fallback-down",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(50),
        ),
        backend_order: BackendOrder::AzookeyFirst,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: false, // 送り復元無効（従来動作）
        context_ranking: false,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    client.write_all("1かk \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    let resp = String::from_utf8_lossy(&buf[..n]);

    // 従来の単漢字リストがそのまま返る
    assert_eq!(resp, "1/化/家/書/\n");

    drop(client);
    proxy_handle.abort();
    upstream_handle.abort();
}

/// 直前単語に基づく文脈共起並び替え（肉→切る、服→着る、木→伐る）がプロキシ上で連動することを検証するテスト。
#[tokio::test]
async fn test_proxy_context_ranking_promotes_candidates() {
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();

    let upstream_handle = tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = upstream_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let req = &buf[..n];
                        if req.starts_with("1にく ".as_bytes()) {
                            let _ = stream.write_all("1/肉/\n".as_bytes()).await;
                        } else if req.starts_with("1ふく ".as_bytes()) {
                            let _ = stream.write_all("1/服/\n".as_bytes()).await;
                        } else if req.starts_with("1き ".as_bytes()) {
                            let _ = stream.write_all("1/木/\n".as_bytes()).await;
                        } else if req.starts_with("1きる ".as_bytes()) {
                            // azooKey は平仮名「きる」に対して着る・切る・伐るを返却
                            let _ = stream.write_all("1/着る/切る/伐る/\n".as_bytes()).await;
                        } else {
                            let _ = stream.write_all(b"4\n").await;
                        }
                    }
                });
            }
        }
    });

    let mut predictor = FrequencyPredictor::new(None);
    // 固定頻度: 着=3, 切=2, 伐=1
    predictor.frequencies.insert("きr".to_string(), {
        let mut m = HashMap::default();
        m.insert("着".to_string(), 3);
        m.insert("切".to_string(), 2);
        m.insert("伐".to_string(), 1);
        m
    });
    // 文脈共起: 肉->切る, 服->着る, 木->伐る
    predictor.context_frequencies.insert("肉".to_string(), {
        let mut m = HashMap::default();
        m.insert("切る".to_string(), 10);
        m
    });
    predictor.context_frequencies.insert("服".to_string(), {
        let mut m = HashMap::default();
        m.insert("着る".to_string(), 10);
        m
    });
    predictor.context_frequencies.insert("木".to_string(), {
        let mut m = HashMap::default();
        m.insert("伐る".to_string(), 10);
        m
    });
    predictor.expand_aliases();

    let shared_predictor: SharedPredictor = Arc::new(RwLock::new(predictor));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "mock-primary",
            upstream_addr,
            UpstreamEncoding::Utf8,
            Duration::from_secs(1),
        ),
        yaskkserv2: Backend::new(
            "mock-fallback-down",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(50),
        ),
        backend_order: BackendOrder::AzookeyFirst,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: true,
        context_ranking: true,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    // --- ケース 1: 肉 -> 切る（切） ---
    {
        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        let mut buf = [0u8; 512];
        client.write_all("1にく \n".as_bytes()).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/肉/\n");

        tokio::time::sleep(Duration::from_millis(80)).await;

        client.write_all("1きr \n".as_bytes()).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        let resp = String::from_utf8_lossy(&buf[..n]);
        // 文脈「肉」により「切」が第1候補！
        assert_eq!(resp, "1/切/着/伐/\n");
    }

    tokio::time::sleep(Duration::from_millis(80)).await;

    // --- ケース 2: 服 -> 着る（着） ---
    {
        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        let mut buf = [0u8; 512];
        client.write_all("1ふく \n".as_bytes()).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/服/\n");

        tokio::time::sleep(Duration::from_millis(80)).await;

        client.write_all("1きr \n".as_bytes()).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        let resp = String::from_utf8_lossy(&buf[..n]);
        // 文脈「服」により「着」が第1候補！
        assert_eq!(resp, "1/着/切/伐/\n");
    }

    tokio::time::sleep(Duration::from_millis(80)).await;

    // --- ケース 3: 木 -> 伐る（伐） ---
    // macSKK は ▽ 開始時に先頭 1 文字を機械的に Lookup し、Space で再度 Lookup する。
    // 「き」(▽開始) →「き」(Space・確定) →「き」(次の ▽ 開始) →「きr」の順に届く。
    {
        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        let mut buf = [0u8; 512];
        for _ in 0..3 {
            client.write_all("1き \n".as_bytes()).await.unwrap();
            let n = client.read(&mut buf).await.unwrap();
            assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/木/\n");
            tokio::time::sleep(Duration::from_millis(80)).await;
        }

        client.write_all("1きr \n".as_bytes()).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        let resp = String::from_utf8_lossy(&buf[..n]);
        // 文脈「木」により「伐」が第1候補！
        assert_eq!(resp, "1/伐/着/切/\n");
    }

    proxy_handle.abort();
    upstream_handle.abort();
}

/// context_ranking: false の場合、前回の単語にかかわらず固定頻度順が維持されることを検証するテスト。
#[tokio::test]
async fn test_proxy_context_ranking_disabled() {
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();

    let upstream_handle = tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = upstream_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let req = &buf[..n];
                        if req.starts_with("1にく ".as_bytes()) {
                            let _ = stream.write_all("1/肉/\n".as_bytes()).await;
                        } else if req.starts_with("1きる ".as_bytes()) {
                            let _ = stream.write_all("1/着る/切る/伐る/\n".as_bytes()).await;
                        } else {
                            let _ = stream.write_all(b"4\n").await;
                        }
                    }
                });
            }
        }
    });

    let mut predictor = FrequencyPredictor::new(None);
    // 固定頻度: 着=3, 切=2, 伐=1
    predictor.frequencies.insert("きr".to_string(), {
        let mut m = HashMap::default();
        m.insert("着".to_string(), 3);
        m.insert("切".to_string(), 2);
        m.insert("伐".to_string(), 1);
        m
    });
    predictor.context_frequencies.insert("肉".to_string(), {
        let mut m = HashMap::default();
        m.insert("切る".to_string(), 10);
        m
    });
    predictor.expand_aliases();

    let shared_predictor: SharedPredictor = Arc::new(RwLock::new(predictor));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "mock-primary",
            upstream_addr,
            UpstreamEncoding::Utf8,
            Duration::from_secs(1),
        ),
        yaskkserv2: Backend::new(
            "mock-fallback-down",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(50),
        ),
        backend_order: BackendOrder::AzookeyFirst,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: true,
        context_ranking: false,
        annotation_priority: false, // 文脈連動無効
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    client.write_all("1にく \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/肉/\n");

    client.write_all("1きr \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    let resp = String::from_utf8_lossy(&buf[..n]);

    // context_ranking が無効のため、「肉」の後でも「切」は昇格せず、固定頻度順の「着」が第1候補のまま！
    assert_eq!(resp, "1/着/切/伐/\n");

    drop(client);
    proxy_handle.abort();
    upstream_handle.abort();
}

/// macSKK の補完バースト（ミリ秒単位の連続 Lookup）が発生しても、
/// 直前の確定単語「肉」が保護され、次の手動変換「きr」で「切」が第1候補になることを検証するテスト。
#[tokio::test]
async fn test_proxy_context_protected_against_completion_burst() {
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();

    let upstream_handle = tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = upstream_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let req = &buf[..n];
                        if req.starts_with("1にく ".as_bytes()) {
                            let _ = stream.write_all("1/肉/\n".as_bytes()).await;
                        } else if req.starts_with("1にほん ".as_bytes()) {
                            let _ = stream.write_all("1/日本/\n".as_bytes()).await;
                        } else if req.starts_with("1にほんご ".as_bytes()) {
                            let _ = stream.write_all("1/日本語/\n".as_bytes()).await;
                        } else if req.starts_with("1きる ".as_bytes()) {
                            let _ = stream.write_all("1/着る/切る/伐る/\n".as_bytes()).await;
                        } else {
                            let _ = stream.write_all(b"4\n").await;
                        }
                    }
                });
            }
        }
    });

    let mut predictor = FrequencyPredictor::new(None);
    predictor.frequencies.insert("きr".to_string(), {
        let mut m = HashMap::default();
        m.insert("着".to_string(), 3);
        m.insert("切".to_string(), 2);
        m.insert("伐".to_string(), 1);
        m
    });
    predictor.context_frequencies.insert("肉".to_string(), {
        let mut m = HashMap::default();
        m.insert("切る".to_string(), 10);
        m
    });
    // 日本語に対しては別の単語（仮）
    predictor.context_frequencies.insert("日本語".to_string(), {
        let mut m = HashMap::default();
        m.insert("着る".to_string(), 50);
        m
    });
    predictor.expand_aliases();

    let shared_predictor: SharedPredictor = Arc::new(RwLock::new(predictor));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "mock-primary",
            upstream_addr,
            UpstreamEncoding::Utf8,
            Duration::from_secs(1),
        ),
        yaskkserv2: Backend::new(
            "mock-fallback-down",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(50),
        ),
        backend_order: BackendOrder::AzookeyFirst,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: true,
        context_ranking: true,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    // 1. ユーザーが手動で「肉」を通常変換（Lookup）
    client.write_all("1にく \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/肉/\n");

    // 2. macSKK がキー入力開始により、10ms 間隔で補完スキャン Lookup を連射！
    tokio::time::sleep(Duration::from_millis(10)).await;
    client.write_all("1にほん \n".as_bytes()).await.unwrap();
    let _ = client.read(&mut buf).await.unwrap();

    tokio::time::sleep(Duration::from_millis(10)).await;
    client.write_all("1にほんご \n".as_bytes()).await.unwrap();
    let _ = client.read(&mut buf).await.unwrap();

    // 3. ユーザーが手動で「きr」を通常変換（Spaceキー押下、200ms後）
    tokio::time::sleep(Duration::from_millis(200)).await;
    client.write_all("1きr \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    let resp = String::from_utf8_lossy(&buf[..n]);

    // 補完スキャン「日本語」によって汚染されず、直前の正当な文脈「肉」が保持されたため、
    // 「切」が第1候補として返る！
    assert_eq!(resp, "1/切/着/伐/\n");

    drop(client);
    proxy_handle.abort();
    upstream_handle.abort();
}

/// 促音便動詞（例: "OmoT;ta" -> "おもt"）で、
/// 促音便 "おもった" 由来の語幹「思」が第1候補として返ることを検証する結合テスト。
#[tokio::test]
async fn test_proxy_okuri_expansion_resolves_sokuon_omot() {
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();

    let upstream_handle = tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = upstream_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let req = &buf[..n];
                        if req.starts_with("1おもった ".as_bytes()) {
                            let _ = stream.write_all("1/思った/\n".as_bytes()).await;
                        } else if req.starts_with("1おもって ".as_bytes()) {
                            let _ = stream.write_all("1/思って/想って/\n".as_bytes()).await;
                        } else if req.starts_with("1おもつ ".as_bytes()) {
                            let _ = stream.write_all("1/重つ/\n".as_bytes()).await;
                        } else if req.starts_with("1おもち ".as_bytes()) {
                            let _ = stream.write_all("1/重血/お持ち/お餅/\n".as_bytes()).await;
                        } else {
                            let _ = stream.write_all(b"4\n").await;
                        }
                    }
                });
            }
        }
    });

    let predictor = FrequencyPredictor::new(None);
    let shared_predictor: SharedPredictor = Arc::new(RwLock::new(predictor));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "azookey-mock",
            upstream_addr,
            UpstreamEncoding::Utf8,
            Duration::from_secs(1),
        ),
        yaskkserv2: Backend::new(
            "fallback-down",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(50),
        ),
        backend_order: BackendOrder::AzookeyFirst,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: true,
        context_ranking: false,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    // "1おもt " -> "おもった", "おもって" から語幹 "思", "想" が最優先で抽出される
    client.write_all("1おもt \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    let resp = String::from_utf8_lossy(&buf[..n]);
    assert_eq!(resp, "1/思/想/重/重血/お持/お餅/\n");

    drop(client);
    proxy_handle.abort();
    upstream_handle.abort();
}

/// 拗音縮約動詞（例: "WaraChau" -> "わらc"）で、
/// "わらっちゃう" 由来の語幹「笑」が返ることを検証する結合テスト。
#[tokio::test]
async fn test_proxy_okuri_expansion_resolves_youon_warac() {
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();

    let upstream_handle = tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = upstream_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let req = &buf[..n];
                        if req.starts_with("1わらっちゃう ".as_bytes()) {
                            let _ = stream
                                .write_all("1/笑っちゃう/嗤っちゃう/\n".as_bytes())
                                .await;
                        } else {
                            let _ = stream.write_all(b"4\n").await;
                        }
                    }
                });
            }
        }
    });

    let predictor = FrequencyPredictor::new(None);
    let shared_predictor: SharedPredictor = Arc::new(RwLock::new(predictor));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "azookey-mock",
            upstream_addr,
            UpstreamEncoding::Utf8,
            Duration::from_secs(1),
        ),
        yaskkserv2: Backend::new(
            "fallback-down",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(50),
        ),
        backend_order: BackendOrder::AzookeyFirst,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: true,
        context_ranking: false,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    // "1わらc " -> "わらっちゃう" から語幹 "笑", "嗤" が抽出される
    client.write_all("1わらc \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    let resp = String::from_utf8_lossy(&buf[..n]);
    assert_eq!(resp, "1/笑/嗤/\n");

    drop(client);
    proxy_handle.abort();
    upstream_handle.abort();
}

/// 意志・推量拗音動詞（例: "TabeYou" -> "たべy"）で、
/// "たべよう" 由来の語幹「食べ」が返ることを検証する結合テスト。
#[tokio::test]
async fn test_proxy_okuri_expansion_resolves_youon_tabey() {
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();

    let upstream_handle = tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = upstream_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let req = &buf[..n];
                        if req.starts_with("1たべよう ".as_bytes()) {
                            let _ = stream.write_all("1/食べよう/\n".as_bytes()).await;
                        } else {
                            let _ = stream.write_all(b"4\n").await;
                        }
                    }
                });
            }
        }
    });

    let predictor = FrequencyPredictor::new(None);
    let shared_predictor: SharedPredictor = Arc::new(RwLock::new(predictor));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "azookey-mock",
            upstream_addr,
            UpstreamEncoding::Utf8,
            Duration::from_secs(1),
        ),
        yaskkserv2: Backend::new(
            "fallback-down",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(50),
        ),
        backend_order: BackendOrder::AzookeyFirst,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: true,
        context_ranking: false,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    // "1たべy " -> "たべよう" から語幹 "食べ" が抽出される
    client.write_all("1たべy \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    let resp = String::from_utf8_lossy(&buf[..n]);
    assert_eq!(resp, "1/食べ/\n");

    drop(client);
    proxy_handle.abort();
    upstream_handle.abort();
}

/// 送りキー 'e'（例: "つかe"）から "つかえ" を復元し、語幹 "使" が返ることを検証するテスト。
#[tokio::test]
async fn test_proxy_okuri_expansion_resolves_tsukae() {
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();

    let upstream_handle = tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = upstream_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let req = &buf[..n];
                        if req.starts_with("1つかえ ".as_bytes()) {
                            let _ = stream
                                .write_all("1/使え/仕え/遣え/支え/\n".as_bytes())
                                .await;
                        } else if req.starts_with("1つかえる ".as_bytes()) {
                            let _ = stream.write_all("1/使える/仕える/\n".as_bytes()).await;
                        } else {
                            let _ = stream.write_all(b"4\n").await;
                        }
                    }
                });
            }
        }
    });

    let predictor = FrequencyPredictor::new(None);
    let shared_predictor: SharedPredictor = Arc::new(RwLock::new(predictor));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "azookey-mock",
            upstream_addr,
            UpstreamEncoding::Utf8,
            Duration::from_secs(1),
        ),
        yaskkserv2: Backend::new(
            "fallback-down",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(50),
        ),
        backend_order: BackendOrder::AzookeyFirst,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: true,
        context_ranking: false,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    // "1つかe " -> "つかえ" から語幹 "使" が抽出される
    client.write_all("1つかe \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    let resp = String::from_utf8_lossy(&buf[..n]);
    assert_eq!(resp, "1/使/仕/遣/支/\n");

    drop(client);
    proxy_handle.abort();
    upstream_handle.abort();
}

/// annotation_priority が有効な場合、システム辞書掲載語や注釈付き語が優先昇格し、
/// 無効（false）にした場合は元のバックエンド返却順が維持されることを検証するテスト。
#[tokio::test]
async fn test_proxy_annotation_priority() {
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();

    let upstream_handle = tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = upstream_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let req = &buf[..n];
                        if req.starts_with(b"1\xe3\x81\xa8\xe3\x81\x86\xe3\x81\x8d\xe3\x82\x87\xe3\x81\x86 ") {
                            // "1とうきょう " -> 辞書外の造語が先頭、2番目が東京、3番目が注釈付き
                            let _ = stream
                                .write_all("1/謎造語xyz/東京/時間;時刻/\n".as_bytes())
                                .await;
                        } else {
                            let _ = stream.write_all(b"4\n").await;
                        }
                    }
                });
            }
        }
    });

    let shared_predictor: SharedPredictor =
        Arc::new(std::sync::RwLock::new(FrequencyPredictor::new(None)));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    // 1. annotation_priority = true のプロキシ
    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "mock-primary-down",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(50),
        ),
        yaskkserv2: Backend::new(
            "mock-fallback",
            upstream_addr,
            UpstreamEncoding::Utf8,
            Duration::from_secs(1),
        ),
        backend_order: BackendOrder::AzookeyFirst,
        predictor: shared_predictor.clone(),
        lookup_cache: Default::default(),
        okuri_expansion: false,
        context_ranking: false,
        annotation_priority: true, // システム辞書・注釈優先有効
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    // CoreServices DictionaryServices の初回フレームワーク初期化（~700-900ms）を無関係な語で済ませ、
    // 本番デーモン起動後と同じ状態で「謎造語xyz」と「東京」の未キャッシュ比較を検証する
    let _ = ruskkserv::system_dict::is_annotated_or_in_dict("日本", None);

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    client.write_all("1とうきょう \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    let resp = String::from_utf8_lossy(&buf[..n]);

    // 謎造語xyz は最下位（末尾）に沈み、東京および時間;時刻が上位に来ていること
    assert!(resp.starts_with("1/"), "unexpected resp: {resp:?}");
    assert!(resp.ends_with("/謎造語xyz/\n"), "unexpected resp: {resp:?}");

    drop(client);
    proxy_handle.abort();
    upstream_handle.abort();
}

/// Fallback (yaskkserv2) の個別タイムアウト設定が overall_deadline (850ms) より短い場合、
/// 850ms まで待たずに指定した fallback.timeout で速やかにタイムアウトすることを検証するテスト。
#[tokio::test]
async fn test_proxy_respects_fallback_timeout() {
    // Primary は即座に 4\n (miss) を返すモック
    let primary_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary_addr = primary_listener.local_addr().unwrap();
    let primary_handle = tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = primary_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let _ = stream.write_all(b"4\n").await;
                    }
                });
            }
        }
    });

    // Fallback は接続を受け付けるが応答しない（ハング状態をシミュレート）
    let fallback_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fallback_addr = fallback_listener.local_addr().unwrap();
    let fallback_handle = tokio::spawn(async move {
        let mut held_streams = Vec::new();
        while let Ok((stream, _)) = fallback_listener.accept().await {
            held_streams.push(stream);
        }
    });

    let shared_predictor: SharedPredictor =
        Arc::new(std::sync::RwLock::new(FrequencyPredictor::new(None)));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "mock-primary-miss",
            primary_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(200),
        ),
        yaskkserv2: Backend::new(
            "mock-fallback-hang",
            fallback_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(120), // 850ms より十分短い 120ms を指定
        ),
        backend_order: BackendOrder::AzookeyFirst,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: false,
        context_ranking: false,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    let start = tokio::time::Instant::now();
    client.write_all("1みとうろく \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    let elapsed = start.elapsed();

    assert_eq!(&buf[..n], b"4\n");
    assert!(
        elapsed < Duration::from_millis(450),
        "fallback timeout (120ms) should trigger well before 850ms overall deadline, took {:?}",
        elapsed
    );

    drop(client);
    proxy_handle.abort();
    primary_handle.abort();
    fallback_handle.abort();
}

/// 送りなし見出し（「がそ」「みぎや」「げそ」等）で Primary (azooKey) が送り仮名・助詞混じり断片（貸そ/右や/解そ）を
/// 先頭に返したり、frequencies の登録候補（→）を欠いている場合、
/// Fallback (yaskkserv2) とマージ・再整列して「画素」「→」「下足」が第1候補になることを検証するテスト。
#[tokio::test]
async fn test_proxy_okuri_nashi_demotes_fragments_and_merges_fallback() {
    let primary_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary_addr = primary_listener.local_addr().unwrap();
    let primary_handle = tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = primary_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let req = &buf[..n];
                        if req.starts_with("1がそ ".as_bytes()) {
                            let _ = stream.write_all("1/貸そ/画素/\n".as_bytes()).await;
                        } else if req.starts_with("1みぎや ".as_bytes()) {
                            let _ = stream.write_all("1/右矢/右や/\n".as_bytes()).await;
                        } else if req.starts_with("1げそ ".as_bytes()) {
                            let _ = stream.write_all("1/解そ/\n".as_bytes()).await;
                        } else {
                            let _ = stream.write_all(b"4\n").await;
                        }
                    }
                });
            }
        }
    });

    let fallback_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fallback_addr = fallback_listener.local_addr().unwrap();
    let fallback_handle = tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = fallback_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let req = &buf[..n];
                        if req.starts_with("1がそ ".as_bytes()) {
                            let _ = stream.write_all("1/画素/\n".as_bytes()).await;
                        } else if req.starts_with("1みぎや ".as_bytes()) {
                            let _ = stream.write_all("1/→/⇒/右矢/右谷/\n".as_bytes()).await;
                        } else if req.starts_with("1げそ ".as_bytes()) {
                            let _ = stream.write_all("1/下足/\n".as_bytes()).await;
                        } else {
                            let _ = stream.write_all(b"4\n").await;
                        }
                    }
                });
            }
        }
    });

    let mut predictor = FrequencyPredictor::new(None);
    predictor.frequencies.insert("みぎや".to_string(), {
        let mut m = HashMap::default();
        m.insert("→".to_string(), 1);
        m
    });
    predictor.expand_aliases();
    let shared_predictor: SharedPredictor = Arc::new(std::sync::RwLock::new(predictor));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "mock-primary",
            primary_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(200),
        ),
        yaskkserv2: Backend::new(
            "mock-fallback",
            fallback_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(200),
        ),
        backend_order: BackendOrder::AzookeyFirst,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: true,
        context_ranking: true,
        annotation_priority: true,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    // CoreServices DictionaryServices の初回フレームワーク初期化を無関係な語で済ませ、
    // 単独実行時・並列実行時のいずれでも初回変換デッドライン (850ms) 内で通常辞書判定を検証する
    let _ = ruskkserv::system_dict::is_annotated_or_in_dict("日本", None);

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    // 1. 「がそ」: 「貸そ」ではなく「画素」が第1候補になること
    client.write_all("1がそ \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    let resp_gaso = String::from_utf8_lossy(&buf[..n]);
    assert_eq!(resp_gaso, "1/画素/貸そ/\n");

    // 2. 「みぎや」: Fallback の「→」がマージされて第1候補になり、「右や」が最下位に沈むこと
    client.write_all("1みぎや \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    let resp_migiya = String::from_utf8_lossy(&buf[..n]);
    assert_eq!(resp_migiya, "1/→/右矢/⇒/右谷/右や/\n");

    // 3. 「げそ」: Primary が単一断片「解そ」しか返さなくても、Fallback の「下足」がマージされ第1候補になること
    client.write_all("1げそ \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    let resp_geso = String::from_utf8_lossy(&buf[..n]);
    assert_eq!(resp_geso, "1/下足/解そ/\n");

    drop(client);
    proxy_handle.abort();
    primary_handle.abort();
    fallback_handle.abort();
}

/// 接頭語（`midashi>`）および接尾語（`>midashi`）が通常変換と混同されず、
/// SKK 辞書を持つ Fallback (yaskkserv2) へ優先ルーティングされること、および
/// 送りなし複合名詞（`せつびご`）で Primary が辞書外の誤結合（`設備後`）を返した際に Fallback（`接尾語`）がマージされることを検証するテスト。
#[tokio::test]
async fn test_proxy_prefix_and_suffix_routing() {
    // Primary (azooKey 模擬): `>` 付き見出しを送ると `>` が候補に混入する挙動を再現
    let primary_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary_addr = primary_listener.local_addr().unwrap();
    let primary_handle = tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = primary_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let req = &buf[..n];
                        if req.starts_with("1さい> ".as_bytes()) {
                            let _ = stream.write_all("1/際>/\n".as_bytes()).await;
                        } else if req.starts_with("1>せい ".as_bytes()) {
                            let _ = stream.write_all("1/>製/\n".as_bytes()).await;
                        } else if req.starts_with("1みとうろく ".as_bytes()) {
                            let _ = stream.write_all("1/未登録/\n".as_bytes()).await;
                        } else if req.starts_with("1せつびご ".as_bytes()) {
                            let _ = stream.write_all("1/設備後/\n".as_bytes()).await;
                        } else {
                            let _ = stream.write_all(b"4\n").await;
                        }
                    }
                });
            }
        }
    });

    // Fallback (yaskkserv2 模擬): SKK-JISYO の接頭語・接尾語エントリおよび複合語を持つ
    let fallback_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fallback_addr = fallback_listener.local_addr().unwrap();
    let fallback_handle = tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = fallback_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let req = &buf[..n];
                        if req.starts_with("1さい> ".as_bytes()) {
                            let _ = stream.write_all("1/再/最/歳;?/\n".as_bytes()).await;
                        } else if req.starts_with("1>せい ".as_bytes()) {
                            let _ = stream.write_all("1/性/制/製/生/\n".as_bytes()).await;
                        } else if req.starts_with("1>わたs ".as_bytes()) {
                            let _ = stream.write_all("1/渡/[す/渡/]/\n".as_bytes()).await;
                        } else if req.starts_with("4>せ ".as_bytes()) {
                            let _ = stream.write_all("1/>せい/>せいけん/\n".as_bytes()).await;
                        } else if req.starts_with("1せつびご ".as_bytes()) {
                            let _ = stream.write_all("1/接尾語/\n".as_bytes()).await;
                        } else {
                            let _ = stream.write_all(b"4\n").await;
                        }
                    }
                });
            }
        }
    });

    let predictor = FrequencyPredictor::new(None);
    let shared_predictor: SharedPredictor = Arc::new(std::sync::RwLock::new(predictor));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "mock-primary",
            primary_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(200),
        ),
        yaskkserv2: Backend::new(
            "mock-fallback",
            fallback_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(200),
        ),
        backend_order: BackendOrder::AzookeyFirst,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: true,
        context_ranking: true,
        annotation_priority: true,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    // CoreServices DictionaryServices の初回フレームワーク初期化を無関係な語で済ませ、
    // 単独実行時・並列実行時のいずれでも初回変換デッドライン (850ms) 内で通常辞書判定を検証する
    let _ = ruskkserv::system_dict::is_annotated_or_in_dict("日本", None);

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    // 1. 接頭語 `さい>`: Fallback (yaskkserv2) の `再/最/歳;?` が返り、`歳;?` の注釈で `再` が追い越されないこと
    client.write_all("1さい> \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/再/最/歳;?/\n");

    // 2. 接尾語 `>せい`: Fallback (yaskkserv2) の `性/制/製/生` が返り、`>` が混入しないこと
    client.write_all("1>せい \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/性/制/製/生/\n");

    // 3. 送りあり接尾語 `>わたs`: 送りあり通常動詞と混同されず、角括弧ブロックが展開されて `1/渡/\n` になること
    client.write_all("1>わたs \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/渡/\n");

    // 4. Fallback にない接尾語 `>みとうろく`: `>` を除去した内部読み `みとうろく` で Primary にフォールバックすること
    client
        .write_all("1>みとうろく \n".as_bytes())
        .await
        .unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/未登録/\n");

    // 5. 接尾語補完 `4>せ`: Fallback (yaskkserv2) の見出し補完が返ること
    client.write_all("4>せ \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/>せい/>せいけん/\n");

    // 6. 通常複合名詞 `せつびご`: Primary が大辞林未掲載の `設備後` を返した際、Fallback の `接尾語` がマージされ第1候補になること
    tokio::time::sleep(Duration::from_millis(60)).await;
    client.write_all("1せつびご \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/接尾語/設備後/\n");

    drop(client);
    proxy_handle.abort();
    primary_handle.abort();
    fallback_handle.abort();
}

#[tokio::test]
async fn test_proxy_lookup_cache_hits_and_avoids_upstream() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let primary_req_count = Arc::new(AtomicUsize::new(0));
    let count_clone = Arc::clone(&primary_req_count);

    let primary_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary_addr = primary_listener.local_addr().unwrap();

    let primary_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = primary_listener.accept().await {
            let count = Arc::clone(&count_clone);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 1024];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    count.fetch_add(1, Ordering::SeqCst);
                    let line = String::from_utf8_lossy(&buf[..n]);
                    if line.contains("にほん") {
                        let _ = stream.write_all("1/日本/二本/\n".as_bytes()).await;
                    } else if line.contains("きr") || line.contains("きる") {
                        let _ = stream.write_all("1/切/着/\n".as_bytes()).await;
                    } else {
                        let _ = stream.write_all(b"4\n").await;
                    }
                }
            });
        }
    });

    let shared_predictor: SharedPredictor = Arc::new(std::sync::RwLock::new(FrequencyPredictor::new(None)));
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let lookup_cache = Arc::new(ruskkserv::cache::LookupCache::default());

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "mock-primary",
            primary_addr,
            UpstreamEncoding::Utf8,
            Duration::from_secs(1),
        ),
        yaskkserv2: Backend::new(
            "mock-fallback",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(50),
        ),
        backend_order: BackendOrder::AzookeyFirst,
        predictor: shared_predictor,
        lookup_cache: Arc::clone(&lookup_cache),
        okuri_expansion: false,
        context_ranking: true,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    // 1回目照会: Primary に問い合わせが発生
    client.write_all("1にほん \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/日本/二本/\n");
    let count_after_first = primary_req_count.load(Ordering::SeqCst);
    assert!(count_after_first >= 1);

    // 2回目照会: キャッシュヒットにより Primary への追加照会ゼロ！
    client.write_all("1にほん \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/日本/二本/\n");
    assert_eq!(
        primary_req_count.load(Ordering::SeqCst),
        count_after_first,
        "2回目の照会はキャッシュヒットし、Primary への照会数は増加しないこと"
    );

    // キャッシュをクリア
    lookup_cache.clear();

    // 3回目照会: キャッシュクリア後のため、再び Primary へ照会が行われる
    client.write_all("1にほん \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/日本/二本/\n");
    assert_eq!(
        primary_req_count.load(Ordering::SeqCst),
        count_after_first + 1,
        "キャッシュクリア後の照会は Primary への照会数が増加すること"
    );

    drop(client);
    proxy_handle.abort();
    primary_handle.abort();
}

/// Primary が 350ms 遅延してミス (`4\n`) を返し、Fallback が 550ms かかる場合でも、
/// 200ms 経過時点での並列ヘッジ照会により overall_deadline (850ms) 内に初回変換が成功することを検証する。
/// また Primary が遅延後にヒットした場合は、従来通り Primary が優先されることも確認する。
#[tokio::test]
async fn test_proxy_hedged_fallback_resolves_slow_first_conversion_within_deadline() {
    let primary_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary_addr = primary_listener.local_addr().unwrap();

    let primary_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = primary_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    tokio::time::sleep(Duration::from_millis(350)).await;
                    if req.contains("おそいかち") {
                        let _ = stream.write_all("1/遅い勝ち/\n".as_bytes()).await;
                    } else {
                        let _ = stream.write_all(b"4\n").await;
                    }
                }
            });
        }
    });

    let fallback_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fallback_addr = fallback_listener.local_addr().unwrap();

    let fallback_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = fallback_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    if req.contains("おそいかち") {
                        let _ = stream.write_all("1/フォールバック側/\n".as_bytes()).await;
                    } else {
                        tokio::time::sleep(Duration::from_millis(520)).await;
                        let _ = stream.write_all("1/バックアップ/\n".as_bytes()).await;
                    }
                }
            });
        }
    });

    let shared_predictor: SharedPredictor =
        Arc::new(std::sync::RwLock::new(FrequencyPredictor::new(None)));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "mock-slow-primary",
            primary_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(600),
        ),
        yaskkserv2: Backend::new(
            "mock-slow-fallback",
            fallback_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(850),
        ),
        backend_order: BackendOrder::AzookeyFirst,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: false,
        context_ranking: false,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    // 1. Primary が 350ms でミス + Fallback が 520ms でも、200ms 時点からのヘッジ並列化により
    //    直列合計 (870ms > 850ms) を下回る ~720ms で初回変換がヒットすること
    let start = tokio::time::Instant::now();
    client.write_all("1ばっくあっぷ \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    let elapsed = start.elapsed();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/バックアップ/\n");
    assert!(
        elapsed < Duration::from_millis(840),
        "hedged fallback should finish within overall_deadline, took {:?}",
        elapsed
    );

    // 2. Fallback が高速に返せても、Primary がタイムアウト内 (350ms) でヒットすれば Primary が勝つこと
    client.write_all("1おそいかち \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/遅い勝ち/\n");

    drop(client);
    proxy_handle.abort();
    primary_handle.abort();
    fallback_handle.abort();
}

/// バックエンド応答が overall_deadline (850ms) 直前に到達しても、
/// 同期システム辞書 FFI が予算超過時にスキップされるため、初回変換が 1.0 秒タイムアウトを超えずに応答できることを検証する。
#[tokio::test]
async fn test_proxy_caps_cold_ffi_within_overall_deadline() {
    let primary_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary_addr = primary_listener.local_addr().unwrap();

    let primary_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = primary_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    // FFI 安全マージン（790ms）付近の 780ms 遅延で応答を返す
                    tokio::time::sleep(Duration::from_millis(780)).await;
                    let _ = stream
                        .write_all("1/未知初回語A91/未知初回語B92/未知初回語C93/\n".as_bytes())
                        .await;
                }
            });
        }
    });

    let shared_predictor: SharedPredictor =
        Arc::new(std::sync::RwLock::new(FrequencyPredictor::new(None)));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "mock-near-deadline-primary",
            primary_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(850),
        ),
        yaskkserv2: Backend::new(
            "mock-fallback-down",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(50),
        ),
        backend_order: BackendOrder::AzookeyFirst,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: false,
        context_ranking: false,
        annotation_priority: true,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    let start = tokio::time::Instant::now();
    client.write_all("1ちえんご \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    let elapsed = start.elapsed();

    assert_eq!(
        String::from_utf8_lossy(&buf[..n]),
        "1/未知初回語A91/未知初回語B92/未知初回語C93/\n"
    );
    assert!(
        elapsed < Duration::from_millis(920),
        "cold FFI must stay capped inside overall_deadline, took {:?}",
        elapsed
    );

    drop(client);
    proxy_handle.abort();
    primary_handle.abort();
}

/// 空見出し（`1 \n`）では接続を維持したまま `4\n` を返し、
/// リクエストスマグリング（`1foo 1bar \n`）は不正リクエストとして拒否・切断することを検証するテスト。
#[tokio::test]
async fn test_proxy_rejects_smuggling_and_handles_empty_midashi() {
    let primary_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary_addr = primary_listener.local_addr().unwrap();

    let primary_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = primary_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = &buf[..n];
                    if req.starts_with("1にほん ".as_bytes()) {
                        let _ = stream.write_all("1/日本/\n".as_bytes()).await;
                    } else {
                        let _ = stream.write_all(b"4\n").await;
                    }
                }
            });
        }
    });

    let shared_predictor: SharedPredictor =
        Arc::new(std::sync::RwLock::new(FrequencyPredictor::new(None)));
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "mock-primary",
            primary_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(200),
        ),
        yaskkserv2: Backend::new(
            "mock-fallback-down",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(50),
        ),
        backend_order: BackendOrder::AzookeyFirst,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: false,
        context_ranking: false,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    // 1. 空見出し（`1 \n`）は即座に 4\n が返り、接続は維持されること
    client.write_all(b"1 \n").await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(&buf[..n], b"4\n");

    // 2. 後続の正規リクエストが同一接続で正常に処理されること
    client.write_all("1にほん \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/日本/\n");

    // 3. リクエストスマグリング（内部スペースを含む `1foo 1bar \n`）は拒否され切断（EOF）になること
    client.write_all(b"1foo 1bar \n").await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(n, 0, "smuggling request must close client connection");

    drop(client);
    proxy_handle.abort();
    primary_handle.abort();
}

/// `Yaskkserv2First`（新デフォルト）で、yaskkserv2 ヒット時は azooKey へ照会せず yaskkserv2 の候補を返し、
/// yaskkserv2 ミス時のみ azooKey へフォールバックすることを検証するテスト。
#[tokio::test]
async fn test_proxy_yaskkserv2_first_prefers_yaskkserv2_and_falls_back_to_azookey() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let yaskk_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let yaskk_addr = yaskk_listener.local_addr().unwrap();
    let yaskk_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = yaskk_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = &buf[..n];
                    if req.starts_with("1にほん ".as_bytes()) {
                        let _ = stream.write_all("1/日本/二本/\n".as_bytes()).await;
                    } else {
                        let _ = stream.write_all(b"4\n").await;
                    }
                }
            });
        }
    });

    let azoo_nihon_hits = Arc::new(AtomicUsize::new(0));
    let azoo_nihon_hits_srv = Arc::clone(&azoo_nihon_hits);
    let azoo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let azoo_addr = azoo_listener.local_addr().unwrap();
    let azoo_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = azoo_listener.accept().await {
            let hits = Arc::clone(&azoo_nihon_hits_srv);
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = &buf[..n];
                    if req.starts_with("1にほん ".as_bytes()) {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let _ = stream.write_all("1/azoo日本/\n".as_bytes()).await;
                    } else if req.starts_with("1あずー専用 ".as_bytes()) {
                        let _ = stream.write_all("1/azoo専用/\n".as_bytes()).await;
                    } else {
                        let _ = stream.write_all(b"4\n").await;
                    }
                }
            });
        }
    });

    let shared_predictor: SharedPredictor =
        Arc::new(std::sync::RwLock::new(FrequencyPredictor::new(None)));
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "mock-azookey",
            azoo_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(200),
        ),
        yaskkserv2: Backend::new(
            "mock-yaskkserv2",
            yaskk_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(200),
        ),
        backend_order: BackendOrder::Yaskkserv2First,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: true,
        context_ranking: false,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    // 1. yaskkserv2 がヒットするため、azooKey へは一切照会されず yaskkserv2 候補が返ること
    client.write_all("1にほん \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/日本/二本/\n");
    assert_eq!(azoo_nihon_hits.load(Ordering::SeqCst), 0);

    // 2. yaskkserv2 ミス時のみ azooKey へフォールバックすること
    client.write_all("1あずー専用 \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/azoo専用/\n");

    drop(client);
    proxy_handle.abort();
    yaskk_handle.abort();
    azoo_handle.abort();
}

/// `Yaskkserv2First` で yaskkserv2 の送りあり角括弧ブロック（例: `/[れ/切/]/[る/伐;木を伐る/着/` や `/[っ/思/]/重/想;注釈/`）が
/// 展開され、文脈共起（肉→切、服→着、木→伐）およびシステム辞書優先（`おもt` で `思` が維持）で整列されることを検証するテスト。
#[tokio::test]
async fn test_proxy_yaskkserv2_first_unpacks_bracket_block_and_ranks_with_context() {
    let yaskk_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let yaskk_addr = yaskk_listener.local_addr().unwrap();
    let yaskk_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = yaskk_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = &buf[..n];
                    if req.starts_with("1にく ".as_bytes()) {
                        let _ = stream.write_all("1/肉/\n".as_bytes()).await;
                    } else if req.starts_with("1ふく ".as_bytes()) {
                        let _ = stream.write_all("1/服/\n".as_bytes()).await;
                    } else if req.starts_with("1き ".as_bytes()) {
                        let _ = stream.write_all("1/木/\n".as_bytes()).await;
                    } else if req.starts_with("1きr ".as_bytes()) {
                        let _ = stream
                            .write_all("1/[れ/切/]/[る/伐;木を伐る/着/斬;人を斬る/\n".as_bytes())
                            .await;
                    } else if req.starts_with("1おもt ".as_bytes()) {
                        let _ = stream
                            .write_all("1/[っ/思/]/重/想;注釈/\n".as_bytes())
                            .await;
                    } else {
                        let _ = stream.write_all(b"4\n").await;
                    }
                }
            });
        }
    });

    let mut predictor = FrequencyPredictor::new(None);
    predictor.frequencies.insert("きr".to_string(), {
        let mut m = HashMap::default();
        m.insert("着".to_string(), 3);
        m.insert("切".to_string(), 2);
        m.insert("伐".to_string(), 1);
        m
    });
    predictor.context_frequencies.insert("肉".to_string(), {
        let mut m = HashMap::default();
        m.insert("切る".to_string(), 10);
        m
    });
    predictor.context_frequencies.insert("服".to_string(), {
        let mut m = HashMap::default();
        m.insert("着る".to_string(), 10);
        m
    });
    predictor.context_frequencies.insert("木".to_string(), {
        let mut m = HashMap::default();
        m.insert("伐る".to_string(), 10);
        m
    });
    predictor.expand_aliases();

    let shared_predictor: SharedPredictor = Arc::new(std::sync::RwLock::new(predictor));
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "mock-azookey-down",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(50),
        ),
        yaskkserv2: Backend::new(
            "mock-yaskkserv2",
            yaskk_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(200),
        ),
        backend_order: BackendOrder::Yaskkserv2First,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: true,
        context_ranking: true,
        annotation_priority: true,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    // CoreServices DictionaryServices の初回フレームワーク初期化を無関係な語で済ませる
    let _ = ruskkserv::system_dict::is_annotated_or_in_dict("日本", None);

    // 1. 「おもt」: 角括弧ブロック `[っ/思/]` が展開され、「思う」がシステム辞書にヒットするため
    //    「想;注釈」に追い越されず「思」が第1候補を維持すること
    {
        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        let mut buf = [0u8; 512];
        client.write_all("1おもt \n".as_bytes()).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        let resp = String::from_utf8_lossy(&buf[..n]);
        assert!(resp.starts_with("1/思/"), "expected 思 first, got: {resp}");
        assert!(!resp.contains("[っ"), "brackets should be unpacked: {resp}");
    }

    tokio::time::sleep(Duration::from_millis(80)).await;

    // 2. 文脈「肉」 -> 「きr」は「切」が第1候補
    {
        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        let mut buf = [0u8; 512];
        client.write_all("1にく \n".as_bytes()).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/肉/\n");

        tokio::time::sleep(Duration::from_millis(80)).await;
        client.write_all("1きr \n".as_bytes()).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        let resp = String::from_utf8_lossy(&buf[..n]);
        assert!(resp.starts_with("1/切/"), "expected 切 after 肉, got: {resp}");
        assert!(!resp.contains("[れ"), "brackets should be unpacked: {resp}");
    }

    tokio::time::sleep(Duration::from_millis(80)).await;

    // 3. 文脈「服」 -> 「きr」は「着」が第1候補
    {
        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        let mut buf = [0u8; 512];
        client.write_all("1ふく \n".as_bytes()).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/服/\n");

        tokio::time::sleep(Duration::from_millis(80)).await;
        client.write_all("1きr \n".as_bytes()).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        let resp = String::from_utf8_lossy(&buf[..n]);
        assert!(resp.starts_with("1/着/"), "expected 着 after 服, got: {resp}");
    }

    tokio::time::sleep(Duration::from_millis(80)).await;

    // 4. 文脈「木」 -> 「きr」は「伐;木を伐る」が第1候補
    {
        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        let mut buf = [0u8; 512];
        for _ in 0..3 {
            client.write_all("1き \n".as_bytes()).await.unwrap();
            let n = client.read(&mut buf).await.unwrap();
            assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/木/\n");
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        client.write_all("1きr \n".as_bytes()).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        let resp = String::from_utf8_lossy(&buf[..n]);
        assert!(
            resp.starts_with("1/伐;木を伐る/"),
            "expected 伐 after 木, got: {resp}"
        );
    }

    proxy_handle.abort();
    yaskk_handle.abort();
}

/// `Yaskkserv2First` で yaskkserv2 が送りあり見出しでミスした場合、
/// azooKey 側の送りあり活用展開・語幹抽出がそのまま動作することを検証するテスト。
#[tokio::test]
async fn test_proxy_yaskkserv2_first_okuri_fallback_uses_azookey_expansion() {
    let yaskk_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let yaskk_addr = yaskk_listener.local_addr().unwrap();
    let yaskk_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = yaskk_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let _ = stream.write_all(b"4\n").await;
                }
            });
        }
    });

    let azoo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let azoo_addr = azoo_listener.local_addr().unwrap();
    let azoo_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = azoo_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = &buf[..n];
                    if req.starts_with("1かく ".as_bytes()) {
                        let _ = stream.write_all("1/書く/各/描く/\n".as_bytes()).await;
                    } else if req.starts_with("1まぜがき ".as_bytes()) {
                        let _ = stream
                            .write_all("1/交ぜ書き/混ぜ書き/\n".as_bytes())
                            .await;
                    } else {
                        let _ = stream.write_all(b"4\n").await;
                    }
                }
            });
        }
    });

    let shared_predictor: SharedPredictor =
        Arc::new(std::sync::RwLock::new(FrequencyPredictor::new(None)));
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "mock-azookey",
            azoo_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(500),
        ),
        yaskkserv2: Backend::new(
            "mock-yaskkserv2",
            yaskk_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(200),
        ),
        backend_order: BackendOrder::Yaskkserv2First,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: true,
        context_ranking: false,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    client.write_all("1かk \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/書/描/\n");

    client.write_all("1まぜがk \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/交ぜ書/混ぜ書/\n");

    drop(client);
    proxy_handle.abort();
    yaskk_handle.abort();
    azoo_handle.abort();
}

/// `Yaskkserv2First` においても接頭語・接尾語の判定と、補完の `yaskkserv2` 先 → ミス時 `azookey` が
/// 正しく動作することを検証するテスト。
#[tokio::test]
async fn test_proxy_yaskkserv2_first_preserves_affix_and_completion_order() {
    let yaskk_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let yaskk_addr = yaskk_listener.local_addr().unwrap();
    let yaskk_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = yaskk_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = &buf[..n];
                    if req.starts_with("1さい> ".as_bytes()) {
                        let _ = stream.write_all("1/再/最/歳;?/\n".as_bytes()).await;
                    } else if req.starts_with("1>せい ".as_bytes()) {
                        let _ = stream.write_all("1/性/制/\n".as_bytes()).await;
                    } else if req.starts_with("1>わたs ".as_bytes()) {
                        let _ = stream.write_all("1/渡/[す/渡/]/\n".as_bytes()).await;
                    } else if req.starts_with("4>せ ".as_bytes()) {
                        let _ = stream.write_all("1/>せい/\n".as_bytes()).await;
                    } else if req.starts_with("4にほ ".as_bytes()) {
                        let _ = stream.write_all("1/にほ/にほん/\n".as_bytes()).await;
                    } else {
                        let _ = stream.write_all(b"4\n").await;
                    }
                }
            });
        }
    });

    let azoo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let azoo_addr = azoo_listener.local_addr().unwrap();
    let azoo_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = azoo_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = &buf[..n];
                    if req.starts_with("1さい> ".as_bytes()) {
                        let _ = stream.write_all("1/際>/\n".as_bytes()).await;
                    } else if req.starts_with("1みとうろく ".as_bytes()) {
                        let _ = stream.write_all("1/未登録/\n".as_bytes()).await;
                    } else if req.starts_with("4にほ ".as_bytes()) {
                        let _ = stream.write_all("1/azooにほん/\n".as_bytes()).await;
                    } else if req.starts_with("4あずー ".as_bytes()) {
                        let _ = stream.write_all("1/あずー補完/\n".as_bytes()).await;
                    } else {
                        let _ = stream.write_all(b"4\n").await;
                    }
                }
            });
        }
    });

    let shared_predictor: SharedPredictor =
        Arc::new(std::sync::RwLock::new(FrequencyPredictor::new(None)));
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "mock-azookey",
            azoo_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(200),
        ),
        yaskkserv2: Backend::new(
            "mock-yaskkserv2",
            yaskk_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(200),
        ),
        backend_order: BackendOrder::Yaskkserv2First,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: true,
        context_ranking: false,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    client.write_all("1さい> \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/再/最/歳;?/\n");

    client.write_all("1>せい \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/性/制/\n");

    client.write_all("1>わたs \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/渡/\n");

    // yaskkserv2 にない接尾語は > を除去して azooKey へフォールバックする
    client.write_all("1>みとうろく \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/未登録/\n");

    // 接尾語補完 4>せ は yaskkserv2 直接
    client.write_all("4>せ \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/>せい/\n");

    // 通常補完も yaskkserv2 先 -> ミス時 azooKey
    client.write_all("4にほ \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/にほ/にほん/\n");

    client.write_all("4あずー \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/あずー補完/\n");

    drop(client);
    proxy_handle.abort();
    yaskk_handle.abort();
    azoo_handle.abort();
}

/// 記号見出しで単体の `[` / `]` が候補に含まれる場合（`1/「/」/[/]/\n`）、
/// 送り仮名ブロックと誤認せず `[` / `]` がそのまま保持されることを検証するテスト。
#[tokio::test]
async fn test_proxy_yaskkserv2_first_preserves_literal_bracket_symbols() {
    let yaskk_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let yaskk_addr = yaskk_listener.local_addr().unwrap();
    let yaskk_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = yaskk_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = &buf[..n];
                    if req.starts_with("1きごう ".as_bytes()) {
                        let _ = stream.write_all("1/「/」/[/]/\n".as_bytes()).await;
                    } else {
                        let _ = stream.write_all(b"4\n").await;
                    }
                }
            });
        }
    });

    let shared_predictor: SharedPredictor =
        Arc::new(std::sync::RwLock::new(FrequencyPredictor::new(None)));
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "mock-azookey-down",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(50),
        ),
        yaskkserv2: Backend::new(
            "mock-yaskkserv2",
            yaskk_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(200),
        ),
        backend_order: BackendOrder::Yaskkserv2First,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: true,
        context_ranking: false,
        annotation_priority: true,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let _ = ruskkserv::system_dict::is_annotated_or_in_dict("日本", None);

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    client.write_all("1きごう \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    let resp = String::from_utf8_lossy(&buf[..n]);
    assert!(resp.contains("/「/"), "missing 「 in {resp}");
    assert!(resp.contains("/」/"), "missing 」 in {resp}");
    assert!(resp.contains("/[/"), "literal [ must be preserved: {resp}");
    assert!(resp.contains("/]/"), "literal ] must be preserved: {resp}");

    drop(client);
    proxy_handle.abort();
    yaskk_handle.abort();
}

/// `Yaskkserv2First` で yaskkserv2 が 350ms 遅延してミスを返し、azooKey が 520ms かかる場合でも、
/// 200ms 経過時点でのヘッジ並列起動により overall_deadline (850ms) 内に初回変換が成功することを検証する。
#[tokio::test]
async fn test_proxy_yaskkserv2_first_hedges_slow_yaskkserv2_to_azookey() {
    let yaskk_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let yaskk_addr = yaskk_listener.local_addr().unwrap();
    let yaskk_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = yaskk_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    tokio::time::sleep(Duration::from_millis(350)).await;
                    if req.contains("おそいかち") {
                        let _ = stream.write_all("1/yaskk遅い勝ち/\n".as_bytes()).await;
                    } else {
                        let _ = stream.write_all(b"4\n").await;
                    }
                }
            });
        }
    });

    let azoo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let azoo_addr = azoo_listener.local_addr().unwrap();
    let azoo_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = azoo_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    if req.contains("おそいかち") {
                        let _ = stream.write_all("1/azoo側/\n".as_bytes()).await;
                    } else {
                        tokio::time::sleep(Duration::from_millis(520)).await;
                        let _ = stream.write_all("1/azooバックアップ/\n".as_bytes()).await;
                    }
                }
            });
        }
    });

    let shared_predictor: SharedPredictor =
        Arc::new(std::sync::RwLock::new(FrequencyPredictor::new(None)));
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "mock-slow-azookey",
            azoo_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(850),
        ),
        yaskkserv2: Backend::new(
            "mock-slow-yaskkserv2",
            yaskk_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(600),
        ),
        backend_order: BackendOrder::Yaskkserv2First,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: false,
        context_ranking: false,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    let start = tokio::time::Instant::now();
    client.write_all("1あずーへっじ \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    let elapsed = start.elapsed();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/azooバックアップ/\n");
    assert!(
        elapsed < Duration::from_millis(840),
        "hedged azookey fallback should finish within overall_deadline, took {:?}",
        elapsed
    );

    // yaskkserv2 が 350ms でヒットすれば azooKey より勝つこと
    client.write_all("1おそいかち \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/yaskk遅い勝ち/\n");

    drop(client);
    proxy_handle.abort();
    yaskk_handle.abort();
    azoo_handle.abort();
}

#[tokio::test]
async fn test_proxy_lookup_cache_normalizes_unregistered_context_keys() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let kir_backend_count = Arc::new(AtomicUsize::new(0));
    let kir_count_clone = Arc::clone(&kir_backend_count);

    let yaskk_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let yaskk_addr = yaskk_listener.local_addr().unwrap();

    let yaskk_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = yaskk_listener.accept().await {
            let kir_count = Arc::clone(&kir_count_clone);
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.contains("やまだ") {
                        let _ = stream.write_all("1/山田/\n".as_bytes()).await;
                    } else if req.contains("たなか") {
                        let _ = stream.write_all("1/田中/\n".as_bytes()).await;
                    } else if req.contains("ふく") {
                        let _ = stream.write_all("1/服/\n".as_bytes()).await;
                    } else if req.contains("きr") {
                        kir_count.fetch_add(1, Ordering::SeqCst);
                        let _ = stream.write_all("1/切/着/\n".as_bytes()).await;
                    } else {
                        let _ = stream.write_all(b"4\n").await;
                    }
                }
            });
        }
    });

    let mut predictor = FrequencyPredictor::new(None);
    predictor.context_frequencies.insert("服".to_string(), {
        let mut m = HashMap::default();
        m.insert("着る".to_string(), 10);
        m
    });
    predictor.expand_aliases();
    let shared_predictor: SharedPredictor = Arc::new(std::sync::RwLock::new(predictor));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let lookup_cache = Arc::new(ruskkserv::cache::LookupCache::default());
    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "mock-azookey-down",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(50),
        ),
        yaskkserv2: Backend::new(
            "mock-yaskkserv2",
            yaskk_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(500),
        ),
        backend_order: BackendOrder::Yaskkserv2First,
        predictor: shared_predictor,
        lookup_cache: Arc::clone(&lookup_cache),
        okuri_expansion: false,
        context_ranking: true,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    // 1. 未登録語「山田」を入力後、「きr」を変換 -> 初回なのでバックエンドを 1 回呼ぶ
    client.write_all("1やまだ \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/山田/\n");

    tokio::time::sleep(Duration::from_millis(60)).await;
    client.write_all("1きr \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/切/着/\n");
    assert_eq!(kir_backend_count.load(Ordering::SeqCst), 1);

    // 2. 別の未登録語「田中」を入力後、再度「きr」を変換 -> 文脈キーが None に正規化されキャッシュヒットし、バックエンド呼び出しは増えないこと
    tokio::time::sleep(Duration::from_millis(60)).await;
    client.write_all("1たなか \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/田中/\n");

    tokio::time::sleep(Duration::from_millis(60)).await;
    client.write_all("1きr \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/切/着/\n");
    assert_eq!(kir_backend_count.load(Ordering::SeqCst), 1);

    // 3. 登録済み文脈語「服」を入力後、「きr」を変換 -> 文脈ルールありのためキャッシュキーが (Some("服"), "きr") となり「着」が先頭に昇格すること
    tokio::time::sleep(Duration::from_millis(60)).await;
    client.write_all("1ふく \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/服/\n");

    tokio::time::sleep(Duration::from_millis(60)).await;
    client.write_all("1きr \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/着/切/\n");
    assert_eq!(kir_backend_count.load(Ordering::SeqCst), 2);

    drop(client);
    proxy_handle.abort();
    yaskk_handle.abort();
}

#[tokio::test]
async fn test_proxy_context_ranking_tracks_registered_non_kanji_context() {
    let yaskk_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let yaskk_addr = yaskk_listener.local_addr().unwrap();

    let yaskk_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = yaskk_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.contains("かーでぃがん") {
                        let _ = stream.write_all("1/カーディガン/\n".as_bytes()).await;
                    } else if req.contains("きr") {
                        let _ = stream.write_all("1/切/着/\n".as_bytes()).await;
                    } else if req.contains("ゆーえすびー") {
                        let _ = stream.write_all("1/USB/\n".as_bytes()).await;
                    } else if req.contains("さs") {
                        let _ = stream.write_all("1/指/挿/\n".as_bytes()).await;
                    } else if req.contains("みとうろく") {
                        let _ = stream.write_all("1/ミトウロク/\n".as_bytes()).await;
                    } else {
                        let _ = stream.write_all(b"4\n").await;
                    }
                }
            });
        }
    });

    let mut predictor = FrequencyPredictor::new(None);
    predictor.context_frequencies.insert("カーディガン".to_string(), {
        let mut m = HashMap::default();
        m.insert("着る".to_string(), 6);
        m
    });
    predictor.context_frequencies.insert("USB".to_string(), {
        let mut m = HashMap::default();
        m.insert("挿す".to_string(), 10);
        m
    });
    predictor.expand_aliases();
    let shared_predictor: SharedPredictor = Arc::new(std::sync::RwLock::new(predictor));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "mock-azookey-down",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(50),
        ),
        yaskkserv2: Backend::new(
            "mock-yaskkserv2",
            yaskk_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(500),
        ),
        backend_order: BackendOrder::Yaskkserv2First,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: false,
        context_ranking: true,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    // 1. 登録済みカタカナ文脈語「カーディガン」を確定後、「きr」で「着」が先頭に昇格すること
    client.write_all("1かーでぃがん \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/カーディガン/\n");

    tokio::time::sleep(Duration::from_millis(60)).await;
    client.write_all("1きr \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/着/切/\n");

    // 2. 再度「カーディガン」→ 未登録カタカナ「ミトウロク」を挟んでも、未登録語は文脈を上書きせず直前の「カーディガン」が維持されること
    tokio::time::sleep(Duration::from_millis(60)).await;
    client.write_all("1かーでぃがん \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/カーディガン/\n");

    tokio::time::sleep(Duration::from_millis(60)).await;
    client.write_all("1みとうろく \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/ミトウロク/\n");

    tokio::time::sleep(Duration::from_millis(60)).await;
    client.write_all("1きr \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/着/切/\n");

    // 3. 登録済み英字文脈語「USB」を確定後、「さs」で「挿」が先頭に昇格すること
    tokio::time::sleep(Duration::from_millis(60)).await;
    client.write_all("1ゆーえすびー \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/USB/\n");

    tokio::time::sleep(Duration::from_millis(60)).await;
    client.write_all("1さs \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/挿/指/\n");

    drop(client);
    proxy_handle.abort();
    yaskk_handle.abort();
}

/// 見出し語補完（opcode 4）において：
/// 1. `yaskkserv2` の辞書順 64 件上限から脱落した `frequencies` 登録見出し語（`かいしゃ`）が先頭に注入されること
/// 2. 直前確定文脈（`病院`）と同一ターゲット（`診る`）を共有する文脈語（`症状` -> `しょうじょう`）が、
///    文脈を一切汚染することなく `4しょ ` の第1補完候補に昇格すること
#[tokio::test]
async fn test_proxy_completion_ranks_and_injects_frequency_and_context() {
    let yaskk_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let yaskk_addr = yaskk_listener.local_addr().unwrap();
    let yaskk_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = yaskk_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = &buf[..n];
                    if req.starts_with("4かい ".as_bytes()) {
                        let _ = stream
                            .write_all("1/かい/かい>/かいあおやぎえき/\n".as_bytes())
                            .await;
                    } else if req.starts_with("1びょういん ".as_bytes()) {
                        let _ = stream.write_all("1/病院/\n".as_bytes()).await;
                    } else if req.starts_with("4しょ ".as_bytes()) {
                        let _ = stream
                            .write_all("1/しょ/しょー/しょうせつ/しょうじょう/\n".as_bytes())
                            .await;
                    } else if req.starts_with("1みr ".as_bytes()) {
                        let _ = stream.write_all("1/見/観/診/\n".as_bytes()).await;
                    } else {
                        let _ = stream.write_all(b"4\n").await;
                    }
                }
            });
        }
    });

    let mut predictor = FrequencyPredictor::new(None);
    predictor.frequencies.insert("かいしゃ".to_string(), {
        let mut m = HashMap::default();
        m.insert("会社".to_string(), 3);
        m
    });
    for (ctx, target, sc) in [
        ("病院", "診る", 10u64),
        ("症状", "診る", 10),
        ("小説", "書く", 10),
    ] {
        predictor
            .context_frequencies
            .entry(ctx.to_string())
            .or_default()
            .insert(target.to_string(), sc);
    }
    predictor.expand_aliases();

    let shared_predictor: SharedPredictor = Arc::new(RwLock::new(predictor));
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "mock-azookey-down",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(20),
        ),
        yaskkserv2: Backend::new(
            "mock-yaskkserv2",
            yaskk_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(200),
        ),
        backend_order: BackendOrder::Yaskkserv2First,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: false,
        context_ranking: true,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    // 1. 「4かい 」補完で、yaskkserv2 のレスポンスから漏れていた個人頻度語「かいしゃ」が先頭に注入されること
    client.write_all("4かい \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(
        String::from_utf8_lossy(&buf[..n]),
        "1/かいしゃ/かい/かい>/かいあおやぎえき/\n"
    );

    #[cfg(target_os = "macos")]
    {
        // 2. 「病院」を変換し、直後に「4しょ 」を補完すると、同一「診る」クラスタの「しょうじょう」（症状）が
        //    「しょうせつ」（小説）を抑えて第1候補に昇格すること
        tokio::time::sleep(Duration::from_millis(60)).await;
        client.write_all("1びょういん \n".as_bytes()).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/病院/\n");

        tokio::time::sleep(Duration::from_millis(60)).await;
        client.write_all("4しょ \n".as_bytes()).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        assert_eq!(
            String::from_utf8_lossy(&buf[..n]),
            "1/しょうじょう/しょうせつ/しょ/しょー/\n"
        );

        // 3. 補完リクエストは保留中文脈を汚染しないため、続けて「1みr 」を変換すると「病院」の文脈で「診」が第1候補になること
        tokio::time::sleep(Duration::from_millis(60)).await;
        client.write_all("1みr \n".as_bytes()).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/診/見/観/\n");
    }

    drop(client);
    proxy_handle.abort();
    yaskk_handle.abort();
}

/// 補完（opcode 4）応答から 50ms 未満に手動の `Lookup`（Space 押下）が続いた場合でも、
/// `is_completion_burst` と誤判定せず直前確定文脈の昇格および新規文脈の記録が正しく行われることを検証するテスト。
#[tokio::test]
async fn test_proxy_completion_immediately_followed_by_fast_lookup_preserves_context() {
    let yaskk_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let yaskk_addr = yaskk_listener.local_addr().unwrap();
    let yaskk_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = yaskk_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = &buf[..n];
                    if req.starts_with("1びょういん ".as_bytes()) {
                        let _ = stream.write_all("1/病院/\n".as_bytes()).await;
                    } else if req.starts_with("4み ".as_bytes()) {
                        let _ = stream.write_all("1/み/みみ/\n".as_bytes()).await;
                    } else if req.starts_with("1みr ".as_bytes()) {
                        let _ = stream.write_all("1/見/観/診/\n".as_bytes()).await;
                    } else if req.starts_with("4に ".as_bytes()) {
                        let _ = stream.write_all("1/に/にく/\n".as_bytes()).await;
                    } else if req.starts_with("1にく ".as_bytes()) {
                        let _ = stream.write_all("1/肉/\n".as_bytes()).await;
                    } else if req.starts_with("1きr ".as_bytes()) {
                        let _ = stream.write_all("1/着/切/伐/\n".as_bytes()).await;
                    } else {
                        let _ = stream.write_all(b"4\n").await;
                    }
                }
            });
        }
    });

    let mut predictor = FrequencyPredictor::new(None);
    predictor.context_frequencies.insert("病院".to_string(), {
        let mut m = HashMap::default();
        m.insert("診る".to_string(), 10);
        m
    });
    predictor.context_frequencies.insert("肉".to_string(), {
        let mut m = HashMap::default();
        m.insert("切る".to_string(), 10);
        m
    });
    predictor.expand_aliases();

    let shared_predictor: SharedPredictor = Arc::new(RwLock::new(predictor));
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "mock-azookey-down",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(20),
        ),
        yaskkserv2: Backend::new(
            "mock-yaskkserv2",
            yaskk_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(200),
        ),
        backend_order: BackendOrder::Yaskkserv2First,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: false,
        context_ranking: true,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    // 1. 「病院」を変換
    client.write_all("1びょういん \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/病院/\n");

    // 2. 補完 `4み ` の直後 5ms (< 50ms) で `1みr ` が届いても、「病院」文脈が昇格して「診」が第1候補になること
    tokio::time::sleep(Duration::from_millis(60)).await;
    client.write_all("4み \n".as_bytes()).await.unwrap();
    let _ = client.read(&mut buf).await.unwrap();

    tokio::time::sleep(Duration::from_millis(5)).await;
    client.write_all("1みr \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/診/見/観/\n");

    // 3. 同様に、補完 `4に ` の直後 5ms (< 50ms) で `1にく ` を変換しても「肉」が新規文脈として記録され、次の `1きr ` で「切」が第1候補になること
    tokio::time::sleep(Duration::from_millis(60)).await;
    client.write_all("4に \n".as_bytes()).await.unwrap();
    let _ = client.read(&mut buf).await.unwrap();

    tokio::time::sleep(Duration::from_millis(5)).await;
    client.write_all("1にく \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/肉/\n");

    tokio::time::sleep(Duration::from_millis(60)).await;
    client.write_all("1きr \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/切/着/伐/\n");

    drop(client);
    proxy_handle.abort();
    yaskk_handle.abort();
}

#[tokio::test]
async fn test_proxy_strict_okuri_nashi_excludes_okuri_ari_duplicates_with_zero_fallback() {
    let yaskk_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let yaskk_addr = yaskk_listener.local_addr().unwrap();
    let yaskk_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = yaskk_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = &buf[..n];
                    if req.starts_with("1おおもり ".as_bytes()) {
                        let _ = stream
                            .write_all("1/大盛り/大盛/大森;人名&地名/相森/\n".as_bytes())
                            .await;
                    } else if req.starts_with("1おおもr ".as_bytes()) {
                        let _ = stream.write_all("1/大盛/\n".as_bytes()).await;
                    } else if req.starts_with("1やまもり ".as_bytes()) {
                        let _ = stream.write_all("1/山盛り/山守/\n".as_bytes()).await;
                    } else if req.starts_with("1やまもr ".as_bytes()) {
                        let _ = stream.write_all("1/山盛/\n".as_bytes()).await;
                    } else if req.starts_with("1わりびき ".as_bytes()) {
                        let _ = stream
                            .write_all("1/割引/割引き/割り引き/\n".as_bytes())
                            .await;
                    } else if req.starts_with("1わりびk ".as_bytes()) {
                        let _ = stream.write_all("1/割引/\n".as_bytes()).await;
                    } else if req.starts_with("1うちあわせ ".as_bytes()) {
                        let _ = stream
                            .write_all("1/打ち合わせ/打合せ/\n".as_bytes())
                            .await;
                    } else if req.starts_with("1うちあわs ".as_bytes()) {
                        let _ = stream.write_all("1/打ち合わ/打合わ/\n".as_bytes()).await;
                    } else if req.starts_with("1おかあさん ".as_bytes()) {
                        let _ = stream
                            .write_all("1/お母さん/おっ母さん/\n".as_bytes())
                            .await;
                    } else if req.starts_with("1てんぷら ".as_bytes()) {
                        let _ = stream.write_all("1/天ぷら/天麩羅/\n".as_bytes()).await;
                    } else if req.starts_with("1かならず ".as_bytes()) {
                        let _ = stream.write_all("1/必ず/必らず/\n".as_bytes()).await;
                    } else if req.starts_with("1ある ".as_bytes()) {
                        let _ = stream
                            .write_all("1/或る/有る/在る/ある/\n".as_bytes())
                            .await;
                    } else if req.starts_with("1あr ".as_bytes()) {
                        let _ = stream.write_all("1/有/在/或/\n".as_bytes()).await;
                    } else {
                        let _ = stream.write_all(b"4\n").await;
                    }
                }
            });
        }
    });

    let shared_predictor: SharedPredictor = Arc::new(RwLock::new(FrequencyPredictor::new(None)));
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "mock-azookey-down",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(20),
        ),
        yaskkserv2: Backend::new(
            "mock-yaskkserv2",
            yaskk_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(200),
        ),
        backend_order: BackendOrder::Yaskkserv2First,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: true,
        context_ranking: false,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    let cases = [
        ("1おおもり \n", "1/大盛/大森;人名&地名/相森/\n"),
        ("1おおもr \n", "1/大盛/\n"),
        ("1やまもり \n", "1/山守/\n"),
        ("1わりびき \n", "1/割引/\n"),
        ("1うちあわせ \n", "1/打ち合わせ/打合せ/\n"),
        ("1おかあさん \n", "1/お母さん/おっ母さん/\n"),
        ("1てんぷら \n", "1/天ぷら/天麩羅/\n"),
        ("1かならず \n", "1/必ず/必らず/\n"),
        ("1ある \n", "1/或る/ある/\n"),
    ];

    for (query, expected) in cases {
        client.write_all(query.as_bytes()).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        assert_eq!(
            String::from_utf8_lossy(&buf[..n]),
            expected,
            "query={query:?}"
        );
    }

    drop(client);
    proxy_handle.abort();
    yaskk_handle.abort();
}

#[tokio::test]
async fn test_proxy_lookup_cache_coalesces_non_matching_context_entries() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let kaigi_backend_count = Arc::new(AtomicUsize::new(0));
    let kaigi_count_clone = Arc::clone(&kaigi_backend_count);
    let kir_backend_count = Arc::new(AtomicUsize::new(0));
    let kir_count_clone = Arc::clone(&kir_backend_count);

    let yaskk_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let yaskk_addr = yaskk_listener.local_addr().unwrap();

    let yaskk_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = yaskk_listener.accept().await {
            let kaigi_count = Arc::clone(&kaigi_count_clone);
            let kir_count = Arc::clone(&kir_count_clone);
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.contains("ふく") {
                        let _ = stream.write_all("1/服/\n".as_bytes()).await;
                    } else if req.contains("じかん") {
                        let _ = stream.write_all("1/時間/\n".as_bytes()).await;
                    } else if req.contains("かいぎ") {
                        kaigi_count.fetch_add(1, Ordering::SeqCst);
                        let _ = stream.write_all("1/会議/懐疑/\n".as_bytes()).await;
                    } else if req.contains("きr") {
                        kir_count.fetch_add(1, Ordering::SeqCst);
                        let _ = stream.write_all("1/切/着/\n".as_bytes()).await;
                    } else {
                        let _ = stream.write_all(b"4\n").await;
                    }
                }
            });
        }
    });

    let mut predictor = FrequencyPredictor::new(None);
    predictor.context_frequencies.insert("服".to_string(), {
        let mut m = HashMap::default();
        m.insert("着る".to_string(), 10);
        m
    });
    predictor.context_frequencies.insert("時間".to_string(), {
        let mut m = HashMap::default();
        m.insert("計る".to_string(), 10);
        m
    });
    predictor.expand_aliases();
    let shared_predictor: SharedPredictor = Arc::new(std::sync::RwLock::new(predictor));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let lookup_cache = Arc::new(ruskkserv::cache::LookupCache::default());
    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "mock-azookey-down",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(20),
        ),
        yaskkserv2: Backend::new(
            "mock-yaskkserv2",
            yaskk_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(500),
        ),
        backend_order: BackendOrder::Yaskkserv2First,
        predictor: shared_predictor,
        lookup_cache: Arc::clone(&lookup_cache),
        okuri_expansion: false,
        context_ranking: true,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    // 1. 登録済み文脈語「服」の後に無関係な「かいぎ」を変換 -> バックエンド1回呼び出し後、(None, "かいぎ") へ集約保存されること
    client.write_all("1ふく \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/服/\n");

    tokio::time::sleep(Duration::from_millis(60)).await;
    client.write_all("1かいぎ \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/会議/懐疑/\n");
    assert_eq!(kaigi_backend_count.load(Ordering::SeqCst), 1);
    assert!(lookup_cache.get_by_ref(None, "かいぎ").is_some());
    assert!(lookup_cache.get_by_ref(Some("服"), "かいぎ").is_none());

    // 2. 別の登録済み文脈語「時間」の後に再度「かいぎ」を変換 -> 全候補非該当のため (None, "かいぎ") を再利用しバックエンドを呼ばないこと
    tokio::time::sleep(Duration::from_millis(60)).await;
    client.write_all("1じかん \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/時間/\n");

    tokio::time::sleep(Duration::from_millis(60)).await;
    client.write_all("1かいぎ \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/会議/懐疑/\n");
    assert_eq!(kaigi_backend_count.load(Ordering::SeqCst), 1);
    assert!(lookup_cache.get_by_ref(Some("時間"), "かいぎ").is_none());

    // 3. まず「きr」を文脈なし（直前は「会議」＝未登録文脈語）で変換し (None, "きr") に保存したあと、
    //    「服」確定後に「きr」を変換したときは文脈一致候補「着」が存在するため (None, "きr") を誤再利用せず文脈昇格すること
    tokio::time::sleep(Duration::from_millis(60)).await;
    client.write_all("1きr \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/切/着/\n");
    assert_eq!(kir_backend_count.load(Ordering::SeqCst), 1);

    tokio::time::sleep(Duration::from_millis(60)).await;
    client.write_all("1ふく \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/服/\n");

    tokio::time::sleep(Duration::from_millis(60)).await;
    client.write_all("1きr \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/着/切/\n");
    assert_eq!(kir_backend_count.load(Ordering::SeqCst), 2);
    assert!(lookup_cache.get_by_ref(Some("服"), "きr").is_some());

    drop(client);
    proxy_handle.abort();
    yaskk_handle.abort();
}

#[tokio::test]
async fn test_proxy_morphological_context_and_completion_okuri_caches() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let comp_count = Arc::new(AtomicUsize::new(0));
    let comp_count_srv = Arc::clone(&comp_count);
    let probe_count = Arc::new(AtomicUsize::new(0));
    let probe_count_srv = Arc::clone(&probe_count);
    let kir_count = Arc::new(AtomicUsize::new(0));
    let kir_count_srv = Arc::clone(&kir_count);

    let yaskk_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let yaskk_addr = yaskk_listener.local_addr().unwrap();

    let yaskk_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = yaskk_listener.accept().await {
            let comp_c = Arc::clone(&comp_count_srv);
            let probe_c = Arc::clone(&probe_count_srv);
            let kir_c = Arc::clone(&kir_count_srv);
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = &buf[..n];
                    if req.starts_with("1とりむねにく ".as_bytes()) {
                        let _ = stream.write_all("1/鶏むね肉/\n".as_bytes()).await;
                    } else if req.starts_with("1にく ".as_bytes()) {
                        let _ = stream.write_all("1/肉/\n".as_bytes()).await;
                    } else if req.starts_with("1ひにく ".as_bytes()) {
                        let _ = stream.write_all("1/皮肉/\n".as_bytes()).await;
                    } else if req.starts_with("1きr ".as_bytes()) {
                        kir_c.fetch_add(1, Ordering::SeqCst);
                        let _ = stream.write_all("1/着/切/伐/\n".as_bytes()).await;
                    } else if req.starts_with("4かい ".as_bytes()) {
                        comp_c.fetch_add(1, Ordering::SeqCst);
                        let _ = stream.write_all("1/かい/かいぎ/\n".as_bytes()).await;
                    } else if req.starts_with("1おおもり ".as_bytes()) {
                        let _ = stream.write_all("1/大盛り/大森/\n".as_bytes()).await;
                    } else if req.starts_with("1おおもr ".as_bytes()) {
                        probe_c.fetch_add(1, Ordering::SeqCst);
                        let _ = stream.write_all("1/大盛/\n".as_bytes()).await;
                    } else {
                        let _ = stream.write_all(b"4\n").await;
                    }
                }
            });
        }
    });

    let mut predictor = FrequencyPredictor::new(None);
    predictor.context_frequencies.insert("肉".to_string(), {
        let mut m = HashMap::default();
        m.insert("切る".to_string(), 10);
        m
    });
    predictor.frequencies.insert("かいしゃ".to_string(), {
        let mut m = HashMap::default();
        m.insert("会社".to_string(), 5);
        m
    });
    predictor.expand_aliases();
    let shared_predictor: SharedPredictor = Arc::new(RwLock::new(predictor));

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "mock-azookey-down",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(20),
        ),
        yaskkserv2: Backend::new(
            "mock-yaskkserv2",
            yaskk_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(500),
        ),
        backend_order: BackendOrder::Yaskkserv2First,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: false,
        context_ranking: true,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    // 1. 補完キャッシュの検証: 同一プレフィックス 2 回目はバックエンド照会せず即答すること
    client.write_all("4かい \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(
        String::from_utf8_lossy(&buf[..n]),
        "1/かいしゃ/かい/かいぎ/\n"
    );
    assert_eq!(comp_count.load(Ordering::SeqCst), 1);

    client.write_all("4かい \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(
        String::from_utf8_lossy(&buf[..n]),
        "1/かいしゃ/かい/かいぎ/\n"
    );
    assert_eq!(comp_count.load(Ordering::SeqCst), 1);

    // 2. Strict Okuri プローブキャッシュの検証: 文脈が変わっても `1おおもr ` プローブは 1 回のみ実行されること
    client.write_all("1おおもり \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/大森/\n");
    assert_eq!(probe_count.load(Ordering::SeqCst), 1);

    #[cfg(target_os = "macos")]
    {
        // 3. 形態素解析による複合語文脈ソートと正規化キャッシュ集約:
        //    「鶏むね肉」確定後 -> 主辞「肉」に正規化されて「切」が第1候補になり、
        //    その後に単体「肉」確定後の `1きr ` は `(Some("肉"), "きr")` キャッシュヒットでバックエンド照会が増えないこと
        tokio::time::sleep(Duration::from_millis(60)).await;
        client.write_all("1とりむねにく \n".as_bytes()).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/鶏むね肉/\n");

        tokio::time::sleep(Duration::from_millis(60)).await;
        client.write_all("1きr \n".as_bytes()).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/切/着/伐/\n");
        assert_eq!(kir_count.load(Ordering::SeqCst), 1);

        tokio::time::sleep(Duration::from_millis(60)).await;
        client.write_all("1にく \n".as_bytes()).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/肉/\n");

        // 「肉」確定後に `1おおもり ` を変換（別文脈）-> プローブキャッシュにより probe_count は 1 のまま
        tokio::time::sleep(Duration::from_millis(60)).await;
        client.write_all("1おおもり \n".as_bytes()).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/大森/\n");
        assert_eq!(probe_count.load(Ordering::SeqCst), 1);

        // 再度「肉」確定後に `1きr ` -> 先ほどの「鶏むね肉」時に格納された `(Some("肉"), "きr")` がヒットし kir_count は 1 のまま
        tokio::time::sleep(Duration::from_millis(60)).await;
        client.write_all("1にく \n".as_bytes()).await.unwrap();
        let _ = client.read(&mut buf).await.unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        client.write_all("1きr \n".as_bytes()).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/切/着/伐/\n");
        assert_eq!(kir_count.load(Ordering::SeqCst), 1);

        // 4. 単一形態素「皮肉」では「肉」へ誤爆せず元の順序「着/切/伐」が返ること
        tokio::time::sleep(Duration::from_millis(60)).await;
        client.write_all("1ひにく \n".as_bytes()).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/皮肉/\n");

        tokio::time::sleep(Duration::from_millis(60)).await;
        client.write_all("1きr \n".as_bytes()).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/着/切/伐/\n");
    }

    drop(client);
    proxy_handle.abort();
    yaskk_handle.abort();
}

/// 超長大見出し語（> 512B）による並列増幅 DoS 遮断および文脈世代メモ（predictor 更新追従）の結合テスト
#[tokio::test]
async fn test_proxy_rejects_oversized_midashi_without_upstream_amplification_and_refreshes_context_generation()
 {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();
    let upstream_queries = Arc::new(AtomicUsize::new(0));
    let upstream_queries_srv = Arc::clone(&upstream_queries);

    let upstream_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = upstream_listener.accept().await {
            let counter = Arc::clone(&upstream_queries_srv);
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = &buf[..n];
                    if !req.starts_with("1あ ".as_bytes()) && !req.starts_with(b"4") {
                        counter.fetch_add(1, Ordering::SeqCst);
                    }
                    if req.starts_with("1みとうろくご ".as_bytes()) {
                        let _ = stream.write_all("1/独自文脈語/\n".as_bytes()).await;
                    } else if req.starts_with("1きr ".as_bytes()) {
                        let _ = stream.write_all("1/着/切/伐/\n".as_bytes()).await;
                    } else {
                        let _ = stream.write_all(b"4\n").await;
                    }
                }
            });
        }
    });

    let mut predictor = FrequencyPredictor::new(None);
    predictor.expand_aliases();
    let shared_predictor: SharedPredictor = Arc::new(RwLock::new(predictor));
    let lookup_cache = Arc::new(ruskkserv::cache::LookupCache::default());

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "azoo-mock",
            upstream_addr,
            UpstreamEncoding::Utf8,
            Duration::from_secs(1),
        ),
        yaskkserv2: Backend::new(
            "yaskk-mock",
            upstream_addr,
            UpstreamEncoding::Utf8,
            Duration::from_secs(1),
        ),
        backend_order: BackendOrder::Yaskkserv2First,
        predictor: Arc::clone(&shared_predictor),
        lookup_cache: Arc::clone(&lookup_cache),
        okuri_expansion: true,
        context_ranking: true,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    // 1. 512 バイト超の送りあり見出し・補完を送ってもバックエンドへ一切転送されず即 `4\n` が返り、接続も維持されること
    let before = upstream_queries.load(Ordering::SeqCst);
    let huge_stem = "あ".repeat(200); // 600 bytes > 512
    client
        .write_all(format!("1{huge_stem}k \n").as_bytes())
        .await
        .unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(&buf[..n], b"4\n");

    client
        .write_all(format!("4{huge_stem} \n").as_bytes())
        .await
        .unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(&buf[..n], b"4\n");
    assert_eq!(upstream_queries.load(Ordering::SeqCst), before);

    // 2. Host コマンドの応答フォーマット検証
    client.write_all(b"3 \n").await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(
        String::from_utf8_lossy(&buf[..n]),
        format!("ruskkserv/{proxy_addr}: ")
    );

    // 3. 未登録の文脈語「独自文脈語」を確定後、`1きr ` は元の順序（着/切/伐）となり文脈メモが `None` になるが、
    //    その直後に predictor がホットリロード（generation 更新）されて「独自文脈語 -> 伐」が追加されると、
    //    古いメモが無効化されて即座に「伐」が第1候補に昇格すること
    tokio::time::sleep(Duration::from_millis(60)).await;
    client
        .write_all("1みとうろくご \n".as_bytes())
        .await
        .unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/独自文脈語/\n");

    tokio::time::sleep(Duration::from_millis(60)).await;
    client.write_all("1きr \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/着/切/伐/\n");

    // predictor ホットリロードを模擬（新ルール追加 + expand_aliases で generation 更新 + キャッシュクリア）
    {
        let mut guard = shared_predictor.write().unwrap();
        guard
            .context_frequencies
            .entry("独自文脈語".to_string())
            .or_default()
            .insert("伐る".to_string(), 10);
        guard.expand_aliases();
    }
    lookup_cache.clear();

    tokio::time::sleep(Duration::from_millis(60)).await;
    client.write_all("1きr \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/伐/着/切/\n");

    drop(client);
    proxy_handle.abort();
    upstream_handle.abort();
}

/// macSKK の 2 本接続プール（`SKKServConnectionPool`）を跨いだ 2 文字以上補完直後の連続 Lookup バーストが
/// 直前確定文脈（`病院`）を汚染せず、次の手動変換（`1みr ` → `診`）が維持されることを検証する。
#[tokio::test]
async fn test_proxy_multi_conn_completion_burst_preserves_context() {
    let yaskk_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let yaskk_addr = yaskk_listener.local_addr().unwrap();
    let yaskk_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = yaskk_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = &buf[..n];
                    if req.starts_with("1びょういん ".as_bytes()) {
                        let _ = stream.write_all("1/病院/\n".as_bytes()).await;
                    } else if req.starts_with("4にか ".as_bytes()) {
                        let _ = stream
                            .write_all("1/にか/にかい/にかいめ/\n".as_bytes())
                            .await;
                    } else if req.starts_with("1にかい ".as_bytes()) {
                        let _ = stream.write_all("1/二回/\n".as_bytes()).await;
                    } else if req.starts_with("1にかいめ ".as_bytes()) {
                        let _ = stream.write_all("1/二回目/\n".as_bytes()).await;
                    } else if req.starts_with("1みr ".as_bytes()) {
                        let _ = stream.write_all("1/見/観/診/\n".as_bytes()).await;
                    } else {
                        let _ = stream.write_all(b"4\n").await;
                    }
                }
            });
        }
    });

    let mut predictor = FrequencyPredictor::new(None);
    predictor.context_frequencies.insert("病院".to_string(), {
        let mut m = HashMap::default();
        m.insert("診る".to_string(), 10);
        m
    });
    predictor.context_frequencies.insert("二回".to_string(), {
        let mut m = HashMap::default();
        m.insert("観る".to_string(), 50);
        m
    });
    predictor.context_frequencies.insert("二回目".to_string(), {
        let mut m = HashMap::default();
        m.insert("観る".to_string(), 50);
        m
    });
    predictor.expand_aliases();

    let shared_predictor: SharedPredictor = Arc::new(RwLock::new(predictor));
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "mock-azookey-down",
            "127.0.0.1:1".parse().unwrap(),
            UpstreamEncoding::Utf8,
            Duration::from_millis(20),
        ),
        yaskkserv2: Backend::new(
            "mock-yaskkserv2",
            yaskk_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(200),
        ),
        backend_order: BackendOrder::Yaskkserv2First,
        predictor: shared_predictor,
        lookup_cache: Default::default(),
        okuri_expansion: false,
        context_ranking: true,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut conn1 = TcpStream::connect(proxy_addr).await.unwrap();
    let mut conn2 = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    // 1. conn1 で「病院」を変換
    conn1.write_all("1びょういん \n".as_bytes()).await.unwrap();
    let n = conn1.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/病院/\n");

    // 2. 80ms 後に conn1 で 2 文字補完 `4にか `、直後に conn2 で `1にかい `、続いて conn1 で `1にかいめ ` を送信
    tokio::time::sleep(Duration::from_millis(80)).await;
    conn1.write_all("4にか \n".as_bytes()).await.unwrap();
    let _ = conn1.read(&mut buf).await.unwrap();

    tokio::time::sleep(Duration::from_millis(5)).await;
    conn2.write_all("1にかい \n".as_bytes()).await.unwrap();
    let n = conn2.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/二回/\n");

    tokio::time::sleep(Duration::from_millis(5)).await;
    conn1.write_all("1にかいめ \n".as_bytes()).await.unwrap();
    let n = conn1.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/二回目/\n");

    // 3. 200ms 後の手動変換 `1みr ` では「二回」「二回目」に汚染されず「病院」文脈で「診」が第1候補になること
    tokio::time::sleep(Duration::from_millis(200)).await;
    conn2.write_all("1みr \n".as_bytes()).await.unwrap();
    let n = conn2.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/診/見/観/\n");

    drop(conn1);
    drop(conn2);
    proxy_handle.abort();
    yaskk_handle.abort();
}

/// 送りあり展開（`expand_azookey_okuri`）の一部バリエーションがタイムアウトした際、
/// 1 回目は成功した語幹候補のみを返しつつキャッシュ固定せず（`skip_cache = true`）、
/// 2 回目の再変換で遅延が解消した際に欠落していた語幹候補も含めて全候補が返ることを検証する。
#[tokio::test]
async fn test_proxy_okuri_partial_timeout_does_not_poison_cache() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let delay_second = Arc::new(AtomicBool::new(true));
    let delay_flag = Arc::clone(&delay_second);

    let yaskk_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let yaskk_addr = yaskk_listener.local_addr().unwrap();
    let yaskk_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = yaskk_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let _ = stream.write_all(b"4\n").await;
                }
            });
        }
    });

    let azoo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let azoo_addr = azoo_listener.local_addr().unwrap();
    let azoo_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = azoo_listener.accept().await {
            let delay_flag = Arc::clone(&delay_flag);
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = &buf[..n];
                    if req.starts_with("1かく ".as_bytes()) {
                        let _ = stream.write_all("1/書く/\n".as_bytes()).await;
                    } else if req.starts_with("1かき ".as_bytes()) {
                        if delay_flag.load(Ordering::SeqCst) {
                            tokio::time::sleep(Duration::from_millis(650)).await;
                        }
                        let _ = stream.write_all("1/描き/\n".as_bytes()).await;
                    } else {
                        let _ = stream.write_all(b"4\n").await;
                    }
                }
            });
        }
    });

    let shared_predictor: SharedPredictor = Arc::new(RwLock::new(FrequencyPredictor::new(None)));
    let lookup_cache = Arc::new(ruskkserv::cache::LookupCache::default());
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);

    let proxy = Proxy {
        listen: proxy_addr.to_string(),
        azookey: Backend::new(
            "mock-azookey-partial",
            azoo_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(250),
        ),
        yaskkserv2: Backend::new(
            "mock-yaskkserv2-miss",
            yaskk_addr,
            UpstreamEncoding::Utf8,
            Duration::from_millis(100),
        ),
        backend_order: BackendOrder::Yaskkserv2First,
        predictor: shared_predictor,
        lookup_cache: Arc::clone(&lookup_cache),
        okuri_expansion: true,
        context_ranking: false,
        annotation_priority: false,
    };

    let proxy_handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let mut buf = [0u8; 512];

    // 1 回目: `かき` のみ 650ms 遅延でタイムアウト -> `書` だけ返り、不完全結果なのでキャッシュされないこと
    client.write_all("1かk \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/書/\n");
    assert!(
        lookup_cache.get_by_ref(None, "かk").is_none(),
        "partial timeout result must not be stored in LookupCache"
    );

    // 2 回目: 遅延解消後の再変換では `書` と `描` の両方が返り、キャッシュにも格納されること
    delay_second.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(60)).await;
    client.write_all("1かk \n".as_bytes()).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&buf[..n]), "1/書/描/\n");
    assert!(lookup_cache.get_by_ref(None, "かk").is_some());

    drop(client);
    proxy_handle.abort();
    yaskk_handle.abort();
    azoo_handle.abort();
}
