//! Microbenchmark for `ef_cloud::catalog::Catalog` delta replay (`put`, `remove`, `replace_folder`).
//!
//! Run after build: `cargo run --release -p echofiles-cloud --example bench_catalog`

use std::time::Instant;

use ef_cloud::catalog::{Catalog, Entry};

fn make_entry(i: usize, dir: bool) -> Entry {
    let folder = format!("folder_{:03}", i % 200);
    let path = if dir { format!("folder_{i:03}") } else { format!("{folder}/file_{i:06}.pdf") };
    Entry {
        id: format!("id_{i:06}"),
        parent: String::new(),
        path,
        dir,
        size: if dir { -1 } else { (i as i64) * 1024 },
        modified: 1_730_000_000 + i as i64,
        mime: if dir { "inode/directory".into() } else { "application/pdf".into() },
        md5: String::new(),
    }
}

fn main() {
    let n = 20_000usize;
    let mut base: Vec<Entry> = (0..200).map(|i| make_entry(i, true)).collect();
    base.extend((200..n).map(|i| make_entry(i, false)));
    let mut cat = Catalog::from_entries(base);
    cat.link_parents();

    let t0 = Instant::now();
    for i in n..(n + 2_000) {
        cat.put(make_entry(i, false));
    }
    println!("catalog_put_2k_into_20k     {:.2} ms", t0.elapsed().as_secs_f64() * 1000.0);

    let t1 = Instant::now();
    let fresh: Vec<Entry> = (0..100).map(|j| make_entry(n + 5_000 + j, false)).collect();
    cat.replace_folder("folder_001", fresh);
    println!("catalog_replace_folder_100  {:.2} ms", t1.elapsed().as_secs_f64() * 1000.0);

    let t2 = Instant::now();
    cat.remove("", "folder_002");
    println!("catalog_remove_subtree      {:.2} ms", t2.elapsed().as_secs_f64() * 1000.0);
}
