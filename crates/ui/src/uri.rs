pub fn bytes(n: u64) -> String {
    let mut f = n as f64;
    let mut u = 0;
    while f >= 1024. && u < 4 {
        u += 1;
        f /= 1024.;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{f:.1} {}", ["B", "KiB", "MiB", "GiB", "TiB"][u])
    }
}
