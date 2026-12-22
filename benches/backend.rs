//! Prints the IO backend a one-worker nuclei runtime runs on, as the runtime reports it.

fn main() {
    let rt = nuclei::runtime::Builder::new()
        .worker_threads(1)
        .pin_workers(false)
        .build()
        .expect("the runtime starts");
    println!("{:?}", rt.block_on(async { nuclei::Proactor::backend() }));
}
