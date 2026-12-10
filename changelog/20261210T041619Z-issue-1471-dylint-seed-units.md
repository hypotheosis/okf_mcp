# gate.sh dylint lists the dylint units of the seeded build dir (#1471)

After the seed step, `gate.sh dylint` prints one stderr line,
`gate.sh: seeded build dir for dylint: <N> dylint unit name(s) in <build dir>[: names]`,
so each dylint log records whether the cargo-warm seed holds dylint-toolchain units. The
criterion is a name match: entries up to 4 levels deep in the cargo build directory (from
`cargo metadata`) with "dylint" in the name; up to 10 distinct names are shown. The line
is best effort and never changes the gate's status. Four agentic-suite cases cover it
(units found, none found, listing failure, non-dylint gate). Seeding behaviour is
unchanged. No gate-record field was added.
