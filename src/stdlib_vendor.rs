//! Vendored Go standard-library source, embedded in the `go` binary so go-rs is
//! self-contained (no `$GOROOT` needed at run time). Packages are vendored here
//! once verified to run on go-rs; until then [`crate::pkg`] falls back to
//! `$GOROOT/src`.

/// Every vendored package: its import path and its source — the package
/// directory's buildable `.go` files with their `package` clauses stripped,
/// joined, the same form [`crate::pkg`] produces from a source directory.
/// Real stdlib source, each verified to run on go-rs.
pub const PACKAGES: &[(&str, &str)] = &[
    ("errors", include_str!("../goroot/errors.go")),
    ("sync", include_str!("../goroot/sync.go")),
    ("sync/atomic", include_str!("../goroot/atomic.go")),
    ("time", include_str!("../goroot/time.go")),
    ("unicode/utf8", include_str!("../goroot/utf8.go")),
    ("unicode/utf16", include_str!("../goroot/utf16.go")),
    ("cmp", include_str!("../goroot/cmp.go")),
    ("io", include_str!("../goroot/io.go")),
    ("io/fs", include_str!("../goroot/fs.go")),
    ("internal/oserror", include_str!("../goroot/oserror.go")),
    ("syscall", include_str!("../goroot/syscall.go")),
    ("bufio", include_str!("../goroot/bufio.go")),
    ("bytes", include_str!("../goroot/bytes.go")),
    ("iter", include_str!("../goroot/iter.go")),
    ("slices", include_str!("../goroot/slices.go")),
    ("maps", include_str!("../goroot/maps.go")),
    ("math/bits", include_str!("../goroot/bits.go")),
    ("unicode", include_str!("../goroot/unicode.go")),
    ("regexp", include_str!("../goroot/regexp.go")),
    ("regexp/syntax", include_str!("../goroot/regexp_syntax.go")),
    (
        "container/heap",
        include_str!("../goroot/container_heap.go"),
    ),
    (
        "container/list",
        include_str!("../goroot/container_list.go"),
    ),
    (
        "container/ring",
        include_str!("../goroot/container_ring.go"),
    ),
    ("context", include_str!("../goroot/context.go")),
    ("crypto/md5", include_str!("../goroot/md5.go")),
    ("crypto/sha1", include_str!("../goroot/sha1.go")),
    ("crypto/sha256", include_str!("../goroot/sha256.go")),
    ("encoding/base64", include_str!("../goroot/base64.go")),
    ("encoding/binary", include_str!("../goroot/binary.go")),
    ("encoding/csv", include_str!("../goroot/csv.go")),
    ("encoding/hex", include_str!("../goroot/hex.go")),
    ("flag", include_str!("../goroot/flag.go")),
    ("hash", include_str!("../goroot/hash.go")),
    ("hash/crc32", include_str!("../goroot/crc32.go")),
    ("hash/fnv", include_str!("../goroot/hash_fnv.go")),
    ("internal/byteorder", include_str!("../goroot/byteorder.go")),
    (
        "internal/filepathlite",
        include_str!("../goroot/filepathlite.go"),
    ),
    ("log", include_str!("../goroot/log.go")),
    ("math/rand", include_str!("../goroot/rand.go")),
    ("math/rand/v2", include_str!("../goroot/rand_v2.go")),
    ("path", include_str!("../goroot/path.go")),
    ("path/filepath", include_str!("../goroot/filepath.go")),
    ("text/tabwriter", include_str!("../goroot/tabwriter.go")),
];

/// The source of vendored package `path`, or `None` if it is not vendored.
pub fn source(path: &str) -> Option<String> {
    PACKAGES
        .iter()
        .find(|(p, _)| *p == path)
        .map(|(_, src)| src.to_string())
}
