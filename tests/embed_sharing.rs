//! A search embedding its query doesn't wait for an index update's whole batch. The local model is one per
//! process; a batch holds it a slice at a time and hands it on fairly, so a query embedded during a
//! 2,000-text batch is done long before the batch is.

use std::time::{Duration, Instant};

use memstore::search::{embed, embed_text};

#[tokio::test(flavor = "multi_thread")]
async fn a_query_is_embedded_while_a_large_batch_is() {
    // The model loaded first, so its load time is in neither measurement.
    embed_text("warm up").await.unwrap();
    let texts: Vec<String> = (0..2000)
        .map(|i| {
            format!("passage {i}: checkout latency rose while kafka lag grew on the payment path")
        })
        .collect();
    let batch = tokio::spawn(async move {
        let started = Instant::now();
        embed::embed(texts).await.unwrap();
        started.elapsed()
    });
    // The batch under way.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let started = Instant::now();
    embed_text("checkout latency").await.unwrap();
    let query = started.elapsed();
    let batch = batch.await.unwrap();
    eprintln!("query {query:?} during a {batch:?} batch of 2,000");
    assert!(
        query * 4 < batch,
        "the query waited {query:?} behind a {batch:?} batch"
    );
}
