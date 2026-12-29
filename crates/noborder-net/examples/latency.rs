//! Measures how long input takes to reach another machine, idle and while a
//! file transfer keeps the link busy.
//!
//!   cargo run --release -p noborder-net --example latency             both ends here
//!   cargo run --release -p noborder-net --example latency serve       on one machine
//!   cargo run --release -p noborder-net --example latency <ip:port> <pin>   on the other
//!
//! Each sample is a click sent over the ordered input lane and echoed back;
//! the figures are half of that round trip.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use noborder_core::{ControlPacket, MouseBtn, PeerId};
use noborder_net::{get_primary_lan_ip, BulkPacket, Identity, NetEvent, NetNode, BULK_QUEUE};
use tokio::sync::mpsc;

/// A mouse reporting at 125 Hz.
const INTERVAL: Duration = Duration::from_millis(8);
const SAMPLES: u32 = 2500;

type Events = mpsc::UnboundedReceiver<NetEvent>;
type Bulk = mpsc::Receiver<BulkPacket>;

async fn node() -> Result<(NetNode, u16, Events, Bulk)> {
    let dir = std::env::temp_dir().join(format!("noborder-latency-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir)?;
    let identity = Identity::load_or_create(&dir);
    let _ = std::fs::remove_dir_all(&dir);
    let (events_tx, events) = mpsc::unbounded_channel();
    let (bulk_tx, bulk) = mpsc::channel(BULK_QUEUE);
    let (node, port) =
        NetNode::start(PeerId::new(), "latency".into(), vec![], 0, &identity?, HashMap::new(), events_tx, bulk_tx)
            .await?;
    Ok((node, port, events, bulk))
}

async fn echo(node: NetNode, mut events: Events, mut bulk: Bulk) {
    tokio::spawn(async move { while bulk.recv().await.is_some() {} });
    while let Some(event) = events.recv().await {
        if let NetEvent::Control { from, packet: packet @ ControlPacket::MouseButton { .. } } = event {
            let _ = node.send_control(from, packet);
        }
    }
}

async fn measure(label: &str, node: &NetNode, peer: PeerId, events: &mut Events, first_seq: u32) -> Result<()> {
    let mut one_way = Vec::with_capacity(SAMPLES as usize);
    let mut clock = tokio::time::interval(INTERVAL);
    clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    for seq in first_seq..first_seq + SAMPLES {
        clock.tick().await;
        let sent = Instant::now();
        let click = ControlPacket::MouseButton { seq, button: MouseBtn::Left, pressed: true, x: 0.0, y: 0.0 };
        node.send_control(peer, click)?;
        loop {
            match events.recv().await.context("The connection closed")? {
                NetEvent::Control { packet: ControlPacket::MouseButton { seq: echoed, .. }, .. } if echoed == seq => break,
                NetEvent::PeerDisconnected { .. } => anyhow::bail!("The connection closed"),
                _ => {}
            }
        }
        one_way.push(sent.elapsed().as_secs_f64() * 500.0);
    }
    one_way.sort_by(f64::total_cmp);
    let at = |share: f64| one_way[((one_way.len() - 1) as f64 * share) as usize];
    println!("{label:<22} p50 {:>7.3} ms   p99 {:>7.3} ms   max {:>7.3} ms", at(0.5), at(0.99), at(1.0));
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "serve") {
        let (node, port, events, bulk) = node().await?;
        let ip = get_primary_lan_ip().unwrap_or_else(|| "<this machine's IP>".into());
        println!("On the other machine: latency {ip}:{port} {}", node.pin());
        echo(node, events, bulk).await;
        return Ok(());
    }

    let (addr, pin): (SocketAddr, String) = match &args[..] {
        [addr, pin] => (addr.parse()?, pin.clone()),
        _ => {
            let (other, port, events, bulk) = node().await?;
            let pin = other.pin();
            tokio::spawn(echo(other, events, bulk));
            (([127, 0, 0, 1], port).into(), pin)
        }
    };
    let (node, _, mut events, _bulk) = node().await?;
    let peer = node.connect_and_pair(addr, Some(pin)).await?;
    measure("idle", &node, peer, &mut events, 0).await?;

    let (busy, sent) = (Arc::new(AtomicBool::new(true)), Arc::new(AtomicU64::new(0)));
    let transfer = {
        let (node, busy, sent) = (node.clone(), Arc::clone(&busy), Arc::clone(&sent));
        tokio::spawn(async move {
            let mut stream = node.open_bulk(peer).await?;
            let chunk = ControlPacket::FileChunk { transfer_id: uuid::Uuid::new_v4(), data: vec![7; 256 * 1024] };
            while busy.load(Ordering::Relaxed) {
                stream.send(&chunk).await?;
                sent.fetch_add(256 * 1024, Ordering::Relaxed);
            }
            stream.finish()
        })
    };
    let started = Instant::now();
    measure("while sending a file", &node, peer, &mut events, SAMPLES).await?;
    let rate = sent.load(Ordering::Relaxed) as f64 / 1e6 / started.elapsed().as_secs_f64();
    println!("file throughput during that: {rate:.0} MB/s");
    busy.store(false, Ordering::Relaxed);
    transfer.await??;
    node.shutdown().await;
    Ok(())
}
