//! End-to-end checks on a private usernet (fake coins, loopback only). Ignored by default: they start a
//! real grin node with its test miner and take a few minutes.
//!
//!   cargo test -p orko-grin-core --lib e2e -- --ignored --nocapture --test-threads 1
//!
//! `usernet_invoice_and_send`: wallet A gets block rewards from the miner; B asks A for 10 GRIN with a
//! payment request (invoice), A pays, B finishes it; then A sends 5 GRIN the normal Slatepack way.
//! `mainnet_node_stop_and_memory` (needs internet): the built-in node syncs mainnet headers for a while,
//! peers must accept the patched user agent, and Stop must return in time; memory is printed.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::node::{self, IntegratedNode, NodeSettings};
use crate::*;

const GRIN: u64 = 1_000_000_000;

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("orko-e2e-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn wallet(dir: PathBuf, port: u16, node_api: &str) -> Wallet {
    let s = Settings {
        dir,
        network: Network::Usernet,
        nodes: vec![node_api.to_string()],
        listen_port: port,
        tor: TorMode::Integrated, // never started: Slatepack only
        bridges: vec![],
    };
    let (w, _phrase) = Wallet::create(s, "pass", None, 24).unwrap();
    w.set_tor_off(true);
    w
}

/// The wallet's Foreign API on plain localhost HTTP (what the test miner asks for block rewards).
fn serve_foreign(w: &Wallet) -> grin_api::ApiServer {
    let handler = grin_wallet_controller::controller::ForeignAPIHandlerV2::new(
        w.inst.clone(),
        w.settings.config_path().into(),
        Arc::new(Mutex::new(w.mask.clone())),
        false,
    );
    let mut router = grin_api::Router::new();
    router.add_route("/v2/foreign", Arc::new(handler)).unwrap();
    let mut apis = grin_api::ApiServer::new();
    let addr: std::net::SocketAddr = format!("127.0.0.1:{}", w.settings.listen_port).parse().unwrap();
    apis.start(addr, router, None, tokio::sync::mpsc::channel::<()>(1)).unwrap();
    apis
}

fn spendable(w: &Wallet) -> u64 {
    w.balance(1).map(|(_, i)| i.amount_currently_spendable).unwrap_or(0)
}

fn wait_for(what: &str, secs: u64, mut ok: impl FnMut() -> bool) {
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(secs) {
        if ok() {
            println!("  ok: {what} ({} s)", t.elapsed().as_secs());
            return;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    panic!("timed out: {what}");
}

#[test]
#[ignore]
fn usernet_invoice_and_send() {
    let root = tmp("usernet");
    let api = "http://127.0.0.1:33413";
    crate::select_network(Network::Usernet);
    node::set_globals(Network::Usernet);

    let a = wallet(root.join("a"), 33415, api);
    let b = wallet(root.join("b"), 33416, api);
    let _foreign = serve_foreign(&a);

    // A usernet node of our own with the test miner paying wallet A.
    let ns = NodeSettings {
        network: Network::Usernet,
        dir: root.join("node"),
        api_port: 33413,
        p2p_port: 33414,
        peers: vec![],
        only_these_peers: true,
        archive: false,
        light: true,
        public: false,
    };
    let mut cfg = node::server_config(&ns, &ns.dir).unwrap();
    assert_eq!(cfg.p2p_config.peer_max_inbound_count, Some(8), "light mode sets fewer peers");
    assert_eq!(cfg.p2p_config.peer_max_outbound_count, Some(4));
    cfg.skip_sync_wait = Some(true);
    cfg.p2p_config.seeding_type = grin_p2p::Seeding::None;
    cfg.run_test_miner = Some(true);
    cfg.test_miner_wallet_url = Some("http://127.0.0.1:33415".into());
    if !global::GLOBAL_ACCEPT_FEE_BASE.is_init() {
        global::init_global_accept_fee_base(cfg.pool_config.accept_fee_base);
    }
    if !global::GLOBAL_FUTURE_TIME_LIMIT.is_init() {
        global::init_global_future_time_limit(cfg.future_time_limit);
    }
    let server = grin_servers::Server::start(cfg, None, None, tokio::sync::mpsc::channel::<()>(1)).unwrap();

    println!("mining rewards to wallet A…");
    wait_for("A has 100 GRIN spendable", 600, || spendable(&a) >= 100 * GRIN);

    // ---- payment request: B asks A for 10 GRIN
    let (inv_id, request) = b.issue_invoice(10 * GRIN).unwrap();
    println!("  B issued payment request {inv_id}");
    assert!(b.issue_invoice(0).is_err(), "zero amount refused");
    let info = a.read_invoice(&request).unwrap().expect("A sees a payment request");
    assert_eq!(info.0, 10 * GRIN, "A reads the requested amount before paying");
    // Pasting a request into the normal "process" path must not pay it.
    assert!(a.process_slatepack(&request).is_err(), "a request is never paid without the explicit Pay step");
    let a_before = spendable(&a);
    let opts = SendOptions { tor: false, ..Default::default() };
    let (pay_id, reply) = a.pay_invoice(&request, 1, &opts).unwrap();
    assert_eq!(pay_id, inv_id);
    assert!(b.read_invoice(&reply).unwrap().is_none(), "the reply (encrypted to B) is not a new request");
    assert!(a.pay_invoice(&reply, 1, &opts).is_err(), "a reply cannot be paid again");
    let (outcome, _) = b.process_slatepack(&reply).unwrap();
    assert!(matches!(outcome, ProcessOutcome::Finalized { .. }), "B finishes and posts the payment");
    wait_for("B received 10 GRIN (invoice)", 300, || spendable(&b) == 10 * GRIN);
    let a_tx = a.transaction(&inv_id).unwrap();
    println!("  A paid {} + fee {}", a_tx.amount_debited - a_tx.amount_credited, a_tx.fee.map(|f| f.fee()).unwrap_or(0));
    assert!(a_before > 0);

    // ---- normal Slatepack send A -> B, 5 GRIN
    let out = a.send(5 * GRIN, None, 1, &opts).unwrap();
    let SendOutcome::Slatepack { message, .. } = out else { panic!("expected a Slatepack") };
    let (r, _) = b.process_slatepack(&message).unwrap();
    let ProcessOutcome::Received(ReceiveOutcome::Slatepack(back)) = r else { panic!("B signs and returns") };
    let (fin, _) = a.process_slatepack(&back).unwrap();
    assert!(matches!(fin, ProcessOutcome::Finalized { .. }));
    wait_for("B has 15 GRIN (invoice + send)", 300, || spendable(&b) == 15 * GRIN);

    // ---- fee estimate matches what a real send charges
    let est = a.estimate_fee(2 * GRIN, 1, &opts).unwrap();
    println!("  fee estimate for 2 GRIN: {est}");
    assert!(est > 0 && est < GRIN / 10);

    // ---- payment proof: A pays B's address (Slatepack encrypted to B, proof requested), B checks it
    let (b_addr, _) = b.address().unwrap();
    let out = a.send(2 * GRIN, Some(&b_addr), 1, &opts).unwrap();
    let SendOutcome::Slatepack { message, tx_slate_id, .. } = out else { panic!("expected a Slatepack") };
    let (r, _) = b.process_slatepack(&message).unwrap();
    let ProcessOutcome::Received(ReceiveOutcome::Slatepack(back)) = r else { panic!("B signs and returns") };
    a.process_slatepack(&back).unwrap();
    wait_for("B has 17 GRIN (proof payment)", 300, || spendable(&b) == 17 * GRIN);
    let tx = a.transaction(&tx_slate_id).unwrap();
    assert!(tx.fee.map(|f| f.fee()).unwrap_or(0) == est, "the estimate was the real fee");
    let proof = a.payment_proof(&tx_slate_id).unwrap();
    let (amt, _from, to, sent, received) = b.verify_proof(&proof).unwrap();
    assert_eq!(amt, 2 * GRIN);
    assert_eq!(to, b_addr);
    assert!(received && !sent, "B sees it received this payment");
    let (_, _, _, sent_a, _) = a.verify_proof(&proof).unwrap();
    assert!(sent_a, "A sees it sent this payment");
    let mut bad: serde_json::Value = serde_json::from_str(&proof).unwrap();
    bad["amount"] = serde_json::json!("3000000000");
    assert!(b.verify_proof(&bad.to_string()).is_err(), "a changed amount fails");
    println!("  ok: payment proof verified, tampered proof refused");

    // ---- view key: A sees B's balance without B's keys
    let key = b.view_key().unwrap();
    assert_eq!(key.len(), 64);
    let (total, outs) = a.view_scan(&key, Some(1)).unwrap();
    println!("  view scan of B: {} nanogrin in {} outputs", total, outs.len());
    assert_eq!(total, 17 * GRIN, "view key shows B's whole balance");
    assert!(a.view_scan("zz", None).is_err());
    // Watch-only: the same view key read straight from the node, no wallet open.
    let (wt, tip, wouts) = crate::watch_scan(crate::Network::Usernet, &[api.to_string()], &key, 1).unwrap();
    println!("  watch-only scan of B: {} nanogrin in {} outputs at height {}", wt, wouts.len(), tip);
    assert_eq!(wt, 17 * GRIN, "watch-only scan shows B's whole balance");
    assert_eq!(wouts.iter().map(|o| o.value).sum::<u64>(), wt);
    assert!(tip > 0);
    assert!(crate::watch_scan(crate::Network::Usernet, &[api.to_string()], "zz", 1).is_err());

    // ---- outputs list
    let bo = b.outputs(false).unwrap();
    assert_eq!(bo.iter().map(|o| o.1).sum::<u64>(), 17 * GRIN);
    assert!(bo.iter().all(|o| o.3 == "Unspent"));
    println!("  ok: B has {} unspent outputs", bo.len());

    server.stop();
    let _ = std::fs::remove_dir_all(&root);
    println!("usernet end-to-end: all checks passed");
}

#[test]
fn user_agent_names_the_app() {
    grin_p2p::msg::set_user_agent_suffix(&format!("Orko {}", env!("CARGO_PKG_VERSION")));
    assert_eq!(grin_p2p::msg::user_agent(), format!("MW/Grin 5.5.2 (Orko {})", env!("CARGO_PKG_VERSION")));
}

fn mem_mb() -> u64 {
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-Command", &format!("(Get-Process -Id {}).WorkingSet64", std::process::id())])
        .output();
    out.ok().and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<u64>().ok()).unwrap_or(0) / 1_048_576
}

/// Mainnet for `ORKO_E2E_SECS` seconds (default 240), normal or light (`ORKO_E2E_LIGHT=1`).
#[test]
#[ignore]
fn mainnet_node_stop_and_memory() {
    let secs: u64 = std::env::var("ORKO_E2E_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(240);
    let light = std::env::var("ORKO_E2E_LIGHT").is_ok_and(|v| v == "1");
    let root = tmp(if light { "main-light" } else { "main" });
    let n = IntegratedNode::new(NodeSettings {
        network: Network::Mainnet,
        dir: root.clone(),
        api_port: 43413,
        p2p_port: 43414,
        peers: vec![],
        only_these_peers: false,
        archive: false,
        light,
        public: false,
    });
    println!("light={light} start, memory {} MB", mem_mb());
    n.start().unwrap();
    let t = Instant::now();
    let mut max_peers = 0;
    let mut max_mem = 0;
    while t.elapsed() < Duration::from_secs(secs) {
        std::thread::sleep(Duration::from_secs(20));
        let v = n.view();
        let m = mem_mb();
        max_peers = max_peers.max(v.peer_count);
        max_mem = max_mem.max(m);
        println!(
            "  {:>4} s  {:<10} {:<45} peers {:>3}  headers {:>8}  memory {} MB",
            t.elapsed().as_secs(), v.state, v.sync_text, v.peer_count, v.header.height, m
        );
    }
    let agents: Vec<String> = n.view().peers.iter().map(|p| p.user_agent.clone()).collect();
    println!("  peer agents: {agents:?}");
    assert!(max_peers > 0, "peers accept our handshake (patched user agent)");
    let s = Instant::now();
    n.stop(false); // what the Stop button does now: returns at once
    assert!(s.elapsed() < Duration::from_millis(200), "stop(false) returns at once");
    n.stop(true);
    let took = s.elapsed();
    println!("light={light} stop took {} ms; peak memory {} MB; peers max {}", took.as_millis(), max_mem, max_peers);
    assert_eq!(n.view().state, "stopped");
    let _ = std::fs::remove_dir_all(&root);
}
