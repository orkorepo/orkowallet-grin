//! Read-only view of an external node through its public Foreign API v2
//! (get_tip, get_version, get_header, get_pool_size), plus health probes for the node pool.
//! Peers, stem pool and disk size are not exposed by that API, so they stay empty for remote nodes.

use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use serde::Serialize;
use serde_json::{json, Value};

use crate::node::{BlockView, ChainPoint, NodeView};

fn call(agent: &ureq::Agent, url: &str, method: &str, params: Value) -> Result<Value> {
    let body = json!({"jsonrpc": "2.0", "method": method, "params": params, "id": 1});
    let res: Value = agent
        .post(&format!("{}/v2/foreign", url.trim_end_matches('/')))
        .send_json(body)
        .map_err(|e| anyhow!("node'a ulaşılamadı: {e}"))?
        .into_json()?;
    if !res["error"].is_null() {
        bail!("node hatası: {}", res["error"]["message"]);
    }
    let ok = &res["result"]["Ok"];
    if ok.is_null() {
        bail!("node beklenmeyen yanıt verdi");
    }
    Ok(ok.clone())
}

fn parse_time(s: &str) -> u64 {
    chrono::DateTime::parse_from_rfc3339(s).map(|t| t.timestamp() as u64).unwrap_or(0)
}

/// Result of asking one node for its tip.
#[derive(Clone, Debug, Serialize, Default)]
pub struct NodeProbe {
    pub url: String,
    pub ok: bool,
    pub latency_ms: u64,
    pub height: u64,
    pub error: String,
}

fn probe_one(url: &str) -> NodeProbe {
    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(6)).build();
    let t = Instant::now();
    match call(&agent, url, "get_tip", json!([])) {
        Ok(tip) => NodeProbe {
            url: url.to_string(),
            ok: true,
            latency_ms: t.elapsed().as_millis() as u64,
            height: tip["height"].as_u64().unwrap_or(0),
            error: String::new(),
        },
        Err(e) => NodeProbe { url: url.to_string(), error: e.to_string(), ..Default::default() },
    }
}

/// Ask every node for its tip at the same time (6 s limit each).
pub fn probe_nodes(urls: &[String]) -> Vec<NodeProbe> {
    std::thread::scope(|s| {
        let handles: Vec<_> = urls.iter().map(|u| s.spawn(move || probe_one(u))).collect();
        handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
    })
}

/// Same ordering as `order_by_health`, from health checks that were already made.
pub fn order_from_probes(urls: &[String], probes: &[NodeProbe]) -> Vec<String> {
    let of = |u: &String| probes.iter().find(|p| &p.url == u).cloned().unwrap_or_default();
    let best = urls.iter().map(|u| of(u)).filter(|p| p.ok).map(|p| p.height).max().unwrap_or(0);
    let mut good: Vec<NodeProbe> = urls.iter().map(|u| of(u)).filter(|p| p.ok && p.height + 10 >= best).collect();
    good.sort_by_key(|p| p.latency_ms);
    let mut out: Vec<String> = good.into_iter().map(|p| p.url).collect();
    for u in urls {
        if !out.contains(u) {
            out.push(u.clone());
        }
    }
    out
}

/// Healthy nodes first, fastest first. A node more than 10 blocks behind the best one counts as
/// unhealthy (it would show a stale balance). Unreachable nodes keep their order at the end, so a
/// node that was only briefly down is still tried when everything else fails.
pub fn order_by_health(urls: &[String]) -> Vec<String> {
    let probes = probe_nodes(urls);
    let best = probes.iter().filter(|p| p.ok).map(|p| p.height).max().unwrap_or(0);
    let mut good: Vec<&NodeProbe> = probes.iter().filter(|p| p.ok && p.height + 10 >= best).collect();
    good.sort_by_key(|p| p.latency_ms);
    let mut out: Vec<String> = good.iter().map(|p| p.url.clone()).collect();
    for u in urls {
        if !out.contains(u) {
            out.push(u.clone());
        }
    }
    out
}

fn point(hash: &str, height: u64, difficulty: u64, time: i64) -> ChainPoint {
    ChainPoint { hash: hash.to_string(), height, difficulty, time }
}

/// Snapshot of a remote node: tip, version and the last `blocks` headers. With the previous snapshot of the
/// same node only what is new is asked: nothing but the pool size while the tip is the same, and just the
/// new headers after a new block (a reorganised chain is noticed by its hash and read again in full).
pub fn remote_view(url: &str, blocks: u64, prev: Option<(&NodeView, &str)>) -> Result<(NodeView, String)> {
    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(15)).build();
    let tip = call(&agent, url, "get_tip", json!([]))?;
    let height = tip["height"].as_u64().unwrap_or(0);
    let hash = tip["last_block_pushed"].as_str().unwrap_or_default().to_string();
    let pool_size = || call(&agent, url, "get_pool_size", json!([])).ok().and_then(|p| p.as_u64()).unwrap_or(0) as usize;
    let prev = prev.filter(|(p, _)| !p.block.hash.is_empty() && p.blocks.len() as u64 >= blocks);
    if let Some((p, version)) = prev.filter(|(p, _)| p.block.hash == hash) {
        let mut v = p.clone();
        v.tx_pool_size = pool_size();
        return Ok((v, version.to_string()));
    }
    let prev = prev.filter(|(p, _)| height > p.block.height && height - p.block.height < blocks);
    let version = match prev {
        Some((_, version)) => version.to_string(),
        None => call(&agent, url, "get_version", json!([]))
            .ok()
            .and_then(|v| v["node_version"].as_str().map(String::from))
            .unwrap_or_default(),
    };
    let total_diff = tip["total_difficulty"].as_u64().unwrap_or(0);
    let mut v = NodeView {
        state: "remote".into(),
        synced: true,
        sync_text: "Uzak node".into(),
        sync_percent: Some(100),
        ..Default::default()
    };
    v.tx_pool_size = pool_size();

    let lowest = prev.map(|(p, _)| p.block.height).unwrap_or(height.saturating_sub(blocks));
    let heights: Vec<u64> = (lowest..=height).rev().collect();
    let headers: Vec<Option<Value>> = std::thread::scope(|s| {
        let hs: Vec<_> = heights
            .iter()
            .map(|&h| {
                let agent = agent.clone();
                s.spawn(move || call(&agent, url, "get_header", json!([h, null, null])).ok())
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap_or(None)).collect()
    });
    let mut above: Option<(u64, u64)> = None; // (time, total_difficulty) of the block above
    let mut out = Vec::new();
    let mut tip_time = 0i64;
    for (h, hd) in heights.iter().zip(headers) {
        let Some(hd) = hd else { break };
        let time = parse_time(hd["timestamp"].as_str().unwrap_or_default());
        let td = hd["total_difficulty"].as_u64().unwrap_or(0);
        if let Some((pt, ptd)) = above {
            if let Some(last) = out.last_mut() {
                let b: &mut BlockView = last;
                b.duration = pt.saturating_sub(time);
                b.difficulty = ptd.saturating_sub(td);
            }
        }
        if *h == height {
            tip_time = time as i64;
        }
        out.push(BlockView {
            height: *h as i64,
            hash: hd["hash"].as_str().unwrap_or_default().into(),
            time,
            ..Default::default()
        });
        above = Some((time, td));
    }
    let oldest = out.pop(); // it has no duration/difficulty
    if let Some((p, _)) = prev {
        let joins = out.len() as u64 == height - lowest && oldest.is_some_and(|b| b.hash == p.block.hash);
        if !joins {
            return remote_view(url, blocks, None);
        }
        out.extend(p.blocks.iter().cloned());
        out.truncate(blocks as usize);
    }
    let durations: Vec<u64> = out.iter().map(|b| b.duration).collect();
    if !durations.is_empty() {
        v.average_block_time = durations.iter().sum::<u64>() / durations.len() as u64;
        v.average_difficulty = out.iter().map(|b| b.difficulty).sum::<u64>() / out.len() as u64;
    }
    v.blocks = out;
    // A public node only reports its chain head; a node that serves a tip is in sync with itself.
    v.header = point(&hash, height, total_diff, tip_time);
    v.block = v.header.clone();
    Ok((v, version))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::sync::{Arc, Mutex};

    /// A tiny node: `chain[h]` is the hash of block h. Returns its address and the methods it was asked.
    fn mock(chain: Arc<Mutex<Vec<String>>>) -> (String, Arc<Mutex<Vec<String>>>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                let (chain, log) = (chain.clone(), log.clone());
                std::thread::spawn(move || {
                    let mut r = BufReader::new(c);
                    let mut len = 0;
                    let mut line = String::new();
                    while r.read_line(&mut line).unwrap_or(0) > 2 {
                        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            len = v.trim().parse().unwrap();
                        }
                        line.clear();
                    }
                    let mut body = vec![0; len];
                    r.read_exact(&mut body).unwrap();
                    let q: Value = serde_json::from_slice(&body).unwrap();
                    let m = q["method"].as_str().unwrap().to_string();
                    let ch = chain.lock().unwrap().clone();
                    let tip = ch.len() - 1;
                    let ok = match m.as_str() {
                        "get_tip" => json!({"height": tip, "last_block_pushed": ch[tip], "total_difficulty": tip * 10}),
                        "get_version" => json!({"node_version": "5.5.2"}),
                        "get_pool_size" => json!(3),
                        _ => {
                            let h = q["params"][0].as_u64().unwrap() as usize;
                            let time = chrono::DateTime::from_timestamp(1_700_000_000 + h as i64 * 60, 0).unwrap().to_rfc3339();
                            json!({"hash": ch[h], "timestamp": time, "total_difficulty": h * 10})
                        }
                    };
                    log.lock().unwrap().push(m);
                    let out = json!({"result": {"Ok": ok}}).to_string();
                    let _ = write!(r.get_mut(), "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}", out.len());
                });
            }
        });
        (url, asked)
    }

    #[test]
    fn only_new_headers_are_asked() {
        let chain = Arc::new(Mutex::new((0..50).map(|h| format!("a{h}")).collect::<Vec<_>>()));
        let (url, asked) = mock(chain.clone());
        let same = |a: &NodeView, b: &NodeView| assert_eq!(serde_json::to_value(a).unwrap(), serde_json::to_value(b).unwrap());
        let count = || std::mem::take(&mut *asked.lock().unwrap()).len();

        let (v1, ver) = remote_view(&url, 10, None).unwrap();
        assert_eq!((v1.blocks.len(), count()), (10, 14));
        let (v2, _) = remote_view(&url, 10, Some((&v1, &ver))).unwrap();
        assert_eq!(count(), 2, "same tip: tip and pool size only");
        same(&v1, &v2);

        chain.lock().unwrap().extend(["a50".to_string(), "a51".to_string()]);
        let (v3, ver3) = remote_view(&url, 10, Some((&v2, &ver))).unwrap();
        assert_eq!((count(), ver3.as_str()), (5, "5.5.2"), "two new blocks and the one they join");
        same(&v3, &remote_view(&url, 10, None).unwrap().0);

        // The last block was replaced and one more came: everything is read again.
        *chain.lock().unwrap().last_mut().unwrap() = "b51".into();
        chain.lock().unwrap().push("b52".into());
        let (v4, _) = remote_view(&url, 10, Some((&v3, &ver))).unwrap();
        same(&v4, &remote_view(&url, 10, None).unwrap().0);
        assert_eq!(v4.blocks[1].hash, "b51");
    }
}
