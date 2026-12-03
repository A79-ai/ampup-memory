//! Vector index benchmark on a copy of a real index part's embeddings: latency and recall against the exact top k.
//!
//!   vec_bench copy SRC DST [N]      copy SRC's `vec` column (e.g. gs://…/open.lance), its first N rows, to DST
//!   vec_bench gen DST N [SEED]      N synthetic 1,536-dimension unit vectors in clusters
//!   vec_bench build DST KIND        index DST's vectors: flat | sq | pq<M> (IVF_PQ, M sub-vectors) | rq<BITS> (IVF_RQ)
//!   vec_bench convert DST BITS      index DST again on its index's own centroids: 0 IVF_SQ, 32 IVF_FLAT, else IVF_RQ
//!   vec_bench segs DST              the vector index's segments: kind, rows, partitions, largest partition
//!   vec_bench lopsided SRC DST BITS SRC's first 20k vectors as IVF_RQ, the rest crowded into a few partitions
//!   vec_bench split DST             Lance's own split of oversized partitions (what the nightly tidy runs)
//!   vec_bench run DST Q LABEL NPROBES REFINE [K]
//!                                   search with each query in Q (JSON [{"vec": [...]}], plus 200 of DST's own
//!                                   rows); LABEL `truth` saves the hits and distances, any other compares with them
//!                                   (recall, tie-aware recall, distance error) and reports the index cache's size;
//!                                   with AMPUP_MEMORY_INDEX_RERANK=<n>, each search asks for n x K rows and scores
//!                                   them again from the local half-precision copy (built first), as a search does
use std::time::Instant;

use anyhow::Result;
use arrow_array::{Array, Float32Array, RecordBatch, RecordBatchIterator, cast::AsArray};
use futures::TryStreamExt;
use lance::dataset::{Dataset, WriteMode, WriteParams};
use lance::index::DatasetIndexExt;
use lance::index::vector::VectorIndexParams;
use lance_index::IndexType;
use lance_linalg::distance::MetricType;

#[tokio::main]
async fn main() -> Result<()> {
    let a: Vec<String> = std::env::args().collect();
    match a[1].as_str() {
        "copy" => copy(&a[2], &a[3], a.get(4).map(|n| n.parse()).transpose()?).await,
        "build" => build(&a[2], &a[3]).await,
        "convert" => convert(&a[2], a[3].parse()?).await,
        "segs" => segs(&a[2]).await,
        "lopsided" => lopsided(&a[2], &a[3], a[4].parse()?).await,
        "split" => {
            let mut ds = Dataset::open(&a[2]).await?;
            let t = Instant::now();
            ds.optimize_indices(
                &lance_index::optimize::OptimizeOptions::new().index_names(vec!["vec".into()]),
            )
            .await?;
            println!("split in {:.1} s", t.elapsed().as_secs_f64());
            segs(&a[2]).await
        }
        "gen" => {
            gen_rows(
                &a[2],
                a[3].parse()?,
                a.get(4).map_or(1, |s| s.parse().unwrap()),
            )
            .await
        }
        "info" => {
            let ds = Dataset::open(&a[2]).await?;
            let kind = match ds.index_statistics("vec").await {
                Ok(s) => serde_json::from_str::<serde_json::Value>(&s)?["index_type"].to_string(),
                Err(_) => "none".into(),
            };
            println!(
                "{}: {} rows, vector index {kind}",
                a[2],
                ds.count_rows(None).await?
            );
            Ok(())
        }
        "run" => {
            let k = a.get(7).map_or(300, |k| k.parse().unwrap());
            let ef = a.get(8).map(|e| e.parse().unwrap());
            run(&a[2], &a[3], &a[4], a[5].parse()?, a[6].parse()?, k, ef).await
        }
        _ => anyhow::bail!("copy | gen | build | convert | segs | lopsided | split | info | run"),
    }
}

/// Synthetic 1536-dim unit vectors with a low-rank, clustered structure (topics, sub-topics, noise).
async fn gen_rows(dst: &str, n: usize, seed: u64) -> Result<()> {
    use arrow_array::FixedSizeListArray;
    use arrow_schema::{DataType, Field, Schema};
    use rand::{Rng, SeedableRng};
    use std::sync::Arc;
    const D: usize = 1536;
    let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
    let gauss = |rng: &mut rand::rngs::StdRng| -> f32 {
        let u1: f32 = rng.r#gen::<f32>().max(1e-9);
        let u2: f32 = rng.r#gen();
        (-2.0 * u1.ln()).sqrt() * (2.0 * std::f32::consts::PI * u2).cos()
    };
    let topics: Vec<Vec<f32>> = (0..400)
        .map(|_| (0..D).map(|_| gauss(&mut rng)).collect())
        .collect();
    // Sub-topics: a topic plus its own direction, so rows cluster at two scales.
    let subs: Vec<Vec<f32>> = (0..8000)
        .map(|i| {
            let t = &topics[i % topics.len()];
            (0..D).map(|d| t[d] + gauss(&mut rng) * 0.7).collect()
        })
        .collect();
    let schema = Arc::new(Schema::new(vec![Field::new(
        "vec",
        DataType::FixedSizeList(
            Arc::new(Field::new("item", DataType::Float32, true)),
            D as i32,
        ),
        true,
    )]));
    let mut written = 0;
    let mut first = true;
    while written < n {
        let rows = (n - written).min(50_000);
        let mut vals = Vec::with_capacity(rows * D);
        for _ in 0..rows {
            let t = &subs[rng.gen_range(0..subs.len())];
            let mut v: Vec<f32> = t
                .iter()
                .map(|x| x + (rng.r#gen::<f32>() - 0.5) * 1.6)
                .collect();
            let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            v.iter_mut().for_each(|x| *x /= norm);
            vals.extend(v);
        }
        let col = FixedSizeListArray::new(
            Arc::new(Field::new("item", DataType::Float32, true)),
            D as i32,
            Arc::new(Float32Array::from(vals)),
            None,
        );
        let batch = RecordBatch::try_new(schema.clone(), vec![Arc::new(col)])?;
        let reader = RecordBatchIterator::new([Ok(batch)], schema.clone());
        let mode = if first {
            WriteMode::Create
        } else {
            WriteMode::Append
        };
        Dataset::write(
            reader,
            dst,
            Some(WriteParams {
                mode,
                ..Default::default()
            }),
        )
        .await?;
        first = false;
        written += rows;
        println!("  {written} rows");
    }
    Ok(())
}

/// Re-index DST's vectors as IVF_RQ with `bits`, keeping the existing index's IVF centroids (no training).
async fn convert(dst: &str, bits: u8) -> Result<()> {
    use lance::index::DatasetIndexInternalExt;
    use std::sync::Arc;
    let mut ds = Dataset::open(dst).await?;
    let i = ds
        .load_indices()
        .await?
        .iter()
        .find(|i| i.name == "vec")
        .cloned()
        .unwrap();
    let index = ds
        .open_vector_index("vec", &i.uuid, &lance_index::metrics::NoOpMetricsCollector)
        .await?;
    let centroids = index.ivf_model().centroids.clone().unwrap();
    let parts = centroids.len();
    drop(index);
    let ivf =
        lance_index::vector::ivf::IvfBuildParams::try_with_centroids(parts, Arc::new(centroids))?;
    // 0 bits: IVF_SQ again, on the same centroids (a control).
    let params = match bits {
        0 => VectorIndexParams::with_ivf_sq_params(MetricType::L2, ivf, Default::default()),
        // 32 bits: IVF_FLAT, the exact distances (the truth to compare with).
        32 => VectorIndexParams::with_ivf_flat_params(MetricType::L2, ivf),
        _ => VectorIndexParams::with_ivf_rq_params(
            MetricType::L2,
            ivf,
            lance_index::vector::bq::RQBuildParams::with_rotation_type(bits, Default::default()),
        ),
    };
    let t = Instant::now();
    ds.create_index(
        &["vec"],
        IndexType::Vector,
        Some("vec".into()),
        &params,
        true,
    )
    .await?;
    println!(
        "converted to rq{bits} over {parts} partitions in {:.1} s",
        t.elapsed().as_secs_f64()
    );
    Ok(())
}

/// The vector index's segments: kind, rows, partitions and the largest partition.
async fn segs(dst: &str) -> Result<()> {
    use lance::index::DatasetIndexInternalExt;
    let ds = Dataset::open(dst).await?;
    println!(
        "{dst}: version {}, {} rows",
        ds.version().version,
        ds.count_rows(None).await?
    );
    for i in ds.load_indices().await?.iter().filter(|i| i.name == "vec") {
        let index = ds
            .open_vector_index("vec", &i.uuid, &lance_index::metrics::NoOpMetricsCollector)
            .await?;
        let parts = index.ivf_model().num_partitions();
        let sizes: Vec<usize> = (0..parts).map(|p| index.partition_size(p)).collect();
        let kind = match index.quantizer() {
            lance_index::vector::quantizer::Quantizer::Scalar(_) => "IVF_SQ".to_string(),
            lance_index::vector::quantizer::Quantizer::Rabit(q) => {
                format!("IVF_RQ{}", q.num_bits())
            }
            _ => "other".to_string(),
        };
        println!(
            "  segment {}: {kind}, {} rows, {parts} partitions, largest {}",
            i.uuid,
            sizes.iter().sum::<usize>(),
            sizes.iter().max().unwrap_or(&0)
        );
    }
    Ok(())
}

/// DST: SRC's first 20k vectors indexed as IVF_RQ with `bits`, then the rest pulled toward one direction (so they
/// crowd a few partitions), added as a delta and merged, as updates do.
async fn lopsided(src: &str, dst: &str, bits: u8) -> Result<()> {
    use arrow_array::FixedSizeListArray;
    use std::sync::Arc;
    let ds = Dataset::open(src).await?;
    let mut scan = ds.scan();
    scan.project(&["vec"])?;
    let batches: Vec<RecordBatch> = scan.try_into_stream().await?.try_collect().await?;
    let schema = batches[0].schema();
    let field = match schema.field(0).data_type() {
        arrow_schema::DataType::FixedSizeList(f, _) => f.clone(),
        _ => anyhow::bail!("vec"),
    };
    let mut vals: Vec<f32> = vec![];
    for b in &batches {
        let c = b.column(0).as_fixed_size_list();
        vals.extend_from_slice(
            c.values()
                .as_primitive::<arrow_array::types::Float32Type>()
                .values(),
        );
    }
    const D: usize = 1536;
    let n = vals.len() / D;
    let dir: Vec<f32> = vals[..D].to_vec();
    let mk = |rows: &[f32]| -> Result<RecordBatch> {
        let col = FixedSizeListArray::new(
            field.clone(),
            D as i32,
            Arc::new(Float32Array::from(rows.to_vec())),
            None,
        );
        Ok(RecordBatch::try_new(schema.clone(), vec![Arc::new(col)])?)
    };
    let first = 20_000.min(n);
    let w = |b: RecordBatch, mode| {
        let reader = RecordBatchIterator::new([Ok(b)], schema.clone());
        Dataset::write(
            reader,
            dst,
            Some(WriteParams {
                mode,
                ..Default::default()
            }),
        )
    };
    w(mk(&vals[..first * D])?, WriteMode::Create).await?;
    build(dst, &format!("rq{bits}")).await?;
    let mut rest = vals[first * D..].to_vec();
    for v in rest.chunks_mut(D) {
        for (x, d) in v.iter_mut().zip(&dir) {
            *x = *x * 0.5 + d;
        }
        let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        v.iter_mut().for_each(|x| *x /= norm);
    }
    w(mk(&rest)?, WriteMode::Append).await?;
    let mut ds = Dataset::open(dst).await?;
    ds.optimize_indices(&lance_index::optimize::OptimizeOptions::append())
        .await?;
    ds.optimize_indices(&lance_index::optimize::OptimizeOptions::merge(2))
        .await?;
    segs(dst).await
}

async fn copy(src: &str, dst: &str, limit: Option<i64>) -> Result<()> {
    let ds = Dataset::open(src).await?;
    println!("{src}: {} rows", ds.count_rows(None).await?);
    let mut scan = ds.scan();
    scan.project(&["vec"])?;
    if limit.is_some() {
        scan.limit(limit, None)?;
    }
    let mut stream = scan.try_into_stream().await?;
    let (mut held, mut rows, mut first) = (vec![], 0usize, true);
    let t = Instant::now();
    loop {
        let b = stream.try_next().await?;
        if let Some(b) = &b {
            rows += b.num_rows();
            held.push(b.clone());
        }
        if held.len() >= 64 || (b.is_none() && !held.is_empty()) {
            let schema = held[0].schema();
            let reader =
                RecordBatchIterator::new(std::mem::take(&mut held).into_iter().map(Ok), schema);
            let mode = if first {
                WriteMode::Create
            } else {
                WriteMode::Append
            };
            Dataset::write(
                reader,
                dst,
                Some(WriteParams {
                    mode,
                    ..Default::default()
                }),
            )
            .await?;
            first = false;
            println!("  {rows} rows, {:.0} s", t.elapsed().as_secs_f64());
        }
        if b.is_none() {
            break;
        }
    }
    Ok(())
}

async fn build(dst: &str, kind: &str) -> Result<()> {
    let mut ds = Dataset::open(dst).await?;
    let n = ds.count_rows(None).await?;
    let parts = (n as f64).sqrt() as usize;
    use lance_index::vector::{
        hnsw::builder::HnswBuildParams, ivf::IvfBuildParams, sq::builder::SQBuildParams,
    };
    // `<kind>/<partitions>` overrides sqrt(rows).
    let (kind, parts) = match kind.split_once('/') {
        Some((k, p)) => (k, p.parse()?),
        None => (kind, parts),
    };
    let params = match kind {
        "flat" => VectorIndexParams::ivf_flat(parts, MetricType::L2),
        "rq" => VectorIndexParams::ivf_rq(parts, 1, MetricType::L2),
        k if k.starts_with("rq") => {
            VectorIndexParams::ivf_rq(parts, k[2..].parse()?, MetricType::L2)
        }
        "sq" => VectorIndexParams::with_ivf_sq_params(
            MetricType::L2,
            IvfBuildParams::new(parts),
            SQBuildParams::default(),
        ),
        "hnswsq" => VectorIndexParams::with_ivf_hnsw_sq_params(
            MetricType::L2,
            IvfBuildParams::new(parts),
            HnswBuildParams::default(),
            SQBuildParams::default(),
        ),
        k if k.starts_with("pq") => {
            VectorIndexParams::ivf_pq(parts, 8, k[2..].parse()?, MetricType::L2, 50)
        }
        _ => anyhow::bail!("flat | sq | pq<M> | rq<BITS>"),
    };
    let t = Instant::now();
    ds.create_index(
        &["vec"],
        IndexType::Vector,
        Some("vec".into()),
        &params,
        true,
    )
    .await?;
    println!(
        "{kind}: {n} rows, {parts} partitions, built in {:.0} s",
        t.elapsed().as_secs_f64()
    );
    let stats: serde_json::Value = serde_json::from_str(&ds.index_statistics("vec").await?)?;
    println!("  index_type {}", stats["index_type"]);
    Ok(())
}

async fn queries(ds: &Dataset, path: &str) -> Result<Vec<Float32Array>> {
    let given: Vec<serde_json::Value> = serde_json::from_str(&std::fs::read_to_string(path)?)?;
    let mut qs: Vec<Float32Array> = given
        .iter()
        .map(|q| {
            Float32Array::from(
                q["vec"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|x| x.as_f64().unwrap() as f32)
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    // 200 of the part's own rows, spread evenly: facts as queries, beside the real asks.
    let n = ds.count_rows(None).await? as u64;
    let picks: Vec<u64> = (0..200).map(|i| i * n / 200 + 7).collect();
    let b = ds.take(&picks, ds.schema().project(&["vec"])?).await?;
    let col = b.column(0).as_fixed_size_list();
    for i in 0..col.len() {
        qs.push(
            col.value(i)
                .as_primitive::<arrow_array::types::Float32Type>()
                .clone(),
        );
    }
    Ok(qs)
}

async fn run(
    dst: &str,
    qpath: &str,
    label: &str,
    nprobes: usize,
    refine: u32,
    k: usize,
    ef: Option<usize>,
) -> Result<()> {
    let ds = Dataset::open(dst).await?;
    let qs = queries(&ds, qpath).await?;
    let real = qs.len() - 200;
    let rerank = memstore_core::search::rerank::factor();
    if rerank > 0 {
        let t = Instant::now();
        let (files, rows, bytes, _) = memstore_core::search::rerank::build(&ds, "vec").await?;
        println!(
            "local vectors: {files} fragments, {rows} rows, {} MB copied in {:.1} s",
            bytes / 1_000_000,
            t.elapsed().as_secs_f64()
        );
    }
    let truth_path = std::env::var("VB_TRUTH").unwrap_or_else(|_| format!("{dst}.truth{k}.json"));
    let mut hits: Vec<Vec<u64>> = vec![];
    let mut dists: Vec<Vec<f32>> = vec![];
    let (mut cold, mut warm) = (vec![], vec![]);
    for pass in 0..2 {
        for q in &qs {
            let mut scan = ds.scan();
            scan.project::<&str>(&["_distance"])?.with_row_id();
            scan.nearest("vec", q, memstore_core::search::rerank::fetch(k))?
                .nprobes(nprobes);
            if refine > 0 {
                scan.refine(refine);
            }
            if let Some(ef) = ef {
                scan.ef(ef);
            }
            let t = Instant::now();
            let batches: Vec<RecordBatch> = scan.try_into_stream().await?.try_collect().await?;
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            let ids: Vec<u64> = batches
                .iter()
                .flat_map(|b| {
                    b.column_by_name("_rowid")
                        .unwrap()
                        .as_primitive::<arrow_array::types::UInt64Type>()
                        .values()
                        .to_vec()
                })
                .collect();
            let ds_: Vec<f32> = batches
                .iter()
                .flat_map(|b| {
                    b.column_by_name("_distance")
                        .unwrap()
                        .as_primitive::<arrow_array::types::Float32Type>()
                        .values()
                        .to_vec()
                })
                .collect();
            let (ids, ds_, ms) = if rerank > 0 {
                let mut both: Vec<(u64, Option<f32>)> =
                    ids.into_iter().zip(ds_.into_iter().map(Some)).collect();
                memstore_core::search::rerank::exact(&ds, "vec", q, &mut both, Some(k)).await;
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                let (ids, d): (Vec<u64>, Vec<Option<f32>>) = both.into_iter().unzip();
                (
                    ids,
                    d.into_iter().map(|d| d.unwrap_or(f32::NAN)).collect(),
                    ms,
                )
            } else {
                (ids, ds_, ms)
            };
            if pass == 0 {
                cold.push(ms);
                hits.push(ids);
                dists.push(ds_);
            } else {
                warm.push(ms);
            }
        }
    }
    let pct = |v: &mut Vec<f64>, p: f64| {
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        v[((v.len() - 1) as f64 * p) as usize]
    };
    let mut line = format!("first query {:.0} ms; {label:8}", cold[0],);
    line += &format!(
        " nprobes {nprobes:4} refine {refine:2} ef {ef:?} k {k}: first pass p50 {:7.1} p95 {:7.1} ms; again p50 {:7.1} p95 {:7.1} ms",
        pct(&mut cold.clone(), 0.5),
        pct(&mut cold, 0.95),
        pct(&mut warm.clone(), 0.5),
        pct(&mut warm, 0.95)
    );
    let stats = ds.session().index_cache_stats().await;
    line += &format!(
        "; index cache {} MB in {} entries",
        stats.size_bytes / 1_000_000,
        stats.num_entries
    );
    if label == "truth" {
        std::fs::write(&truth_path, serde_json::to_string(&(&hits, &dists))?)?;
    } else {
        let (truth, tdist): (Vec<Vec<u64>>, Vec<Vec<f32>>) =
            serde_json::from_str(&std::fs::read_to_string(&truth_path)?)?;
        // Distance error on rows both found: |index distance - exact distance|.
        let mut errs: Vec<f64> = vec![];
        for i in 0..qs.len() {
            let exact: std::collections::HashMap<u64, f32> = truth[i]
                .iter()
                .copied()
                .zip(tdist[i].iter().copied())
                .collect();
            for (h, d) in hits[i].iter().zip(&dists[i]) {
                if let Some(e) = exact.get(h) {
                    errs.push((d - e).abs() as f64);
                }
            }
        }
        errs.sort_by(|a, b| a.partial_cmp(b).unwrap());
        if !errs.is_empty() {
            line += &format!(
                "; |dist err| mean {:.4} p95 {:.4}",
                errs.iter().sum::<f64>() / errs.len() as f64,
                errs[(errs.len() - 1) * 95 / 100]
            );
        }
        let recall = |range: std::ops::Range<usize>, at: usize| {
            let r: Vec<f64> = range
                .map(|i| {
                    let want: std::collections::HashSet<_> = truth[i].iter().take(at).collect();
                    let got = hits[i].iter().take(at).filter(|h| want.contains(h)).count();
                    got as f64 / want.len().max(1) as f64
                })
                .collect();
            r.iter().sum::<f64>() / r.len() as f64
        };
        line += &format!(
            "; recall@15 asks {:.3} facts {:.3}; recall@{k} asks {:.3} facts {:.3}",
            recall(0..real, 15),
            recall(real..qs.len(), 15),
            recall(0..real, k),
            recall(real..qs.len(), k)
        );
        line += &format!(
            "; recall@100 facts {:.3}",
            recall(real..qs.len(), 100.min(k))
        );
        // Tie-aware: a hit counts when its exact distance is within the exact k-th distance.
        let tied = |at: usize| {
            let mut sum = 0.0;
            for i in real..qs.len() {
                let exact: std::collections::HashMap<u64, f32> = truth[i]
                    .iter()
                    .copied()
                    .zip(tdist[i].iter().copied())
                    .collect();
                let kth = tdist[i][(at - 1).min(tdist[i].len() - 1)];
                let got = hits[i]
                    .iter()
                    .take(at)
                    .filter(|h| exact.get(h).is_some_and(|d| *d <= kth + 1e-6))
                    .count();
                sum += got as f64 / at.min(truth[i].len()) as f64;
            }
            sum / (qs.len() - real) as f64
        };
        line += &format!(
            "; tie-aware recall@15 {:.3} @100 {:.3}",
            tied(15),
            tied(100.min(k))
        );
    }
    println!("{line}");
    Ok(())
}
