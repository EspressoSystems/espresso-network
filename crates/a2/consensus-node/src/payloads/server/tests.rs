use std::net::Ipv4Addr;

use bytes::Bytes;
use consensus_api::payloads::{read_payload, write_frame};
use futures::TryStreamExt;
use tokio::{io::AsyncWriteExt, time::timeout};

use super::*;
use crate::payloads::commitment;

fn offer(view: u64) -> Offer {
    Offer {
        view: ViewNumber::new(view),
        commitment: commitment(view as u8),
        ns_table: Bytes::from_static(b"ns"),
        payload: Bytes::from(vec![view as u8; 10]),
    }
}

fn encoded(view: u64) -> Bytes {
    Bytes::from(bincode::serialize(&VidCommitment::V2(commitment(view as u8))).unwrap())
}

/// The payload stream of `queue`, served on a port of its own.
async fn serving(queue: &PayloadQueue) -> SocketAddr {
    let (addr, server) = bind((Ipv4Addr::LOCALHOST, 0).into(), queue.clone())
        .await
        .unwrap();
    tokio::spawn(server);
    addr
}

/// The next payload `stream` gets, with its head.
async fn take(stream: &mut TcpStream) -> (PayloadHead, Vec<u8>) {
    let taken = async {
        let head: PayloadHead = read_frame(stream).await.unwrap().expect("a head");
        let chunks: Vec<Bytes> = read_payload(stream, head.size).try_collect().await.unwrap();
        (head, chunks.concat())
    };
    timeout(Duration::from_secs(5), taken)
        .await
        .expect("a payload")
}

/// Payloads go to one connection each, a store's acknowledgement reaches the writer, and a
/// payload not acknowledged before its connection closes goes to another.
#[tokio::test]
async fn payloads_are_taken_and_acknowledged() {
    let (queue, mut acks) = PayloadQueue::new();
    let addr = serving(&queue).await;
    let mut first = TcpStream::connect(addr).await.unwrap();
    queue.offer(offer(1));
    let (head, data) = take(&mut first).await;
    assert_eq!((head.view, &head.payload_commitment), (1, &encoded(1)));
    assert_eq!(head.ns_table, Bytes::from_static(b"ns"));
    assert_eq!(data, vec![1; 10]);
    let ack = PayloadAck {
        view: 1,
        payload_commitment: encoded(1),
    };
    write_frame(&mut first, &ack).await.unwrap();
    let acked = timeout(Duration::from_secs(5), acks.recv()).await.unwrap();
    assert_eq!(acked, Some((ViewNumber::new(1), commitment(1))));

    // The first connection takes the next one and closes without acknowledging it.
    queue.offer(offer(2));
    let (head, _) = take(&mut first).await;
    assert_eq!(head.view, 2);
    let mut second = TcpStream::connect(addr).await.unwrap();
    drop(first);
    let (head, data) = take(&mut second).await;
    assert_eq!((head.view, data), (2, vec![2; 10]));
}

/// A connection that sends what is no acknowledgement is closed, and its payload goes to
/// another; an acknowledgement in a form the node never sends frees nothing.
#[tokio::test]
async fn a_failing_connection_gives_its_payload_back() {
    let (queue, mut acks) = PayloadQueue::new();
    let addr = serving(&queue).await;
    let mut first = TcpStream::connect(addr).await.unwrap();
    queue.offer(offer(1));
    take(&mut first).await;
    let ack = PayloadAck {
        view: 1,
        payload_commitment: Bytes::from_static(b"garbage"),
    };
    write_frame(&mut first, &ack).await.unwrap();
    first.write_all(&[0xff; 4]).await.unwrap();

    let mut second = TcpStream::connect(addr).await.unwrap();
    let (head, _) = take(&mut second).await;
    assert_eq!(head.view, 1);
    assert!(acks.try_recv().is_err());
}

/// A connection that closes within a payload gives it back, and another connection gets it
/// whole.
#[tokio::test]
async fn a_payload_cut_off_goes_to_another_connection() {
    let (queue, _acks) = PayloadQueue::new();
    let addr = serving(&queue).await;
    let mut first = TcpStream::connect(addr).await.unwrap();
    let mut large = offer(1);
    large.payload = Bytes::from(vec![1; 64 << 20]);
    queue.offer(large);
    let head: PayloadHead = timeout(Duration::from_secs(5), read_frame(&mut first))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(head.size, 64 << 20);
    drop(first);

    let mut second = TcpStream::connect(addr).await.unwrap();
    let (head, data) = take(&mut second).await;
    assert_eq!(head.view, 1);
    assert_eq!(data.len(), 64 << 20);
}
