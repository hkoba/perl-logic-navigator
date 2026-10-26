# perl-logicnav

A GUI that loads a perl program into a real interpreter (`perl_parse`) and
shows, side by side:

- the **source** of the program and of every module it compiled,
- the **OpTree** of the sub under the cursor, in parse-tree order or in
  execution order,
- the **truth table** of any range of source lines you select: the
  atomic conditions inside the range as columns, and for every
  assignment where control leaves the range (`return` / `die` /
  fall-through / `next` / `last`) with the statements executed on the way.

Built on [libperl-rs](https://github.com/hkoba/libperl-rs) and
[LibPerlRs::Inspect](https://github.com/hkoba/perl-LibPerlRs-Inspect)
(`inspect-core` for the analysis, `inspect-capture` for the live OP
tree), with a [GPUI](https://crates.io/crates/gpui) front end.

## Usage

```sh
perl-logicnav some-program.pl args...
# perl options go after `--`
perl-logicnav -- -Ilib -MDevel::Cover some-program.pl args...
```

The program is compiled (BEGIN blocks and `use` run; the main body does
not) by `perl-logicnav-worker`, a separate process that embeds perl. The
program keeps its own stdin / stdout / stderr (shown in the console
panel); the GUI talks to the worker over a control socket.

| key / mouse | action |
|---|---|
| click a file or sub in the left panel | show it in the source view |
| `ctrl-f`, type | filter the left panel by file name / sub name (`escape` clears, then leaves) |
| `libs (N)` at the top of the left panel | also list files from perl's library directories (`%Config`: privlib, archlib, site, vendor); hidden by default |
| click / shift-click / drag source lines | select a range: its truth table appears below |
| click an op in the OpTree | highlight its source line (and vice versa) |
| `ctrl-t` | OpTree: tree order ⇄ execution order |
| double-click an op (tree mode) | collapse / expand |
| `escape` | clear the selection |
| `ctrl-q` | quit |

### Running the program (debugger)

| key / mouse | action |
|---|---|
| click a line's gutter, or `F9` on the selected line | set / clear a breakpoint (it lands on the next line that starts a statement) |
| `F5` | run the program; at a stop: continue |
| `F11` | step into the next statement (from `loaded`: start and stop at the first one) |
| `F10` | step over: next statement at the same or a shallower sub depth |
| `ctrl-e`, type, `enter` | `eval` a perl expression in the worker; the result goes to the console. At a stop the expression sees the stopped statement's lexicals, so `$y` or `classify(1, 0)` work there |

Every panel has a scrollbar at its right edge (gpui draws none of its
own): drag the thumb or click the track to jump.

A stop highlights the line, selects its op in the OpTree and switches the
source / OpTree to the sub it is in (anonymous and string-eval'd subs
included: their source comes from the interpreter). The toolbar shows the
innermost frame. Subs defined while running (string evals) appear in the
navigator as they come. While the program runs freely the worker is inside
`perl_run` and answers requests only at the next stop or at exit; the
program cannot be run twice in one worker.

## Layout

```
crates/logicnav-protocol      wire types (NDJSON), re-using inspect-core's IR / LogicSpec
crates/perl-logicnav          the GUI (gpui); does not link perl
crates/perl-logicnav-worker   embeds perl: compiles the program, serves sources, op trees, truth tables
examples/perl                 sample scripts
```

The Inspect crates are path dependencies on a sibling checkout
(`../perl-LibPerlRs-Inspect`); the worker is bound at build time to the
perl that `PERL` (or `perl` on `PATH`) points to.

## Build and test

```sh
cargo build                 # target/debug/perl-logicnav and perl-logicnav-worker
cargo test --workspace      # protocol, worker (compile-only and debugger runs), GUI (headless gpui test platform)
cargo run -p perl-logicnav -- examples/perl/guard.pl
```

`perl-logicnav-worker --stdio -- script.pl` serves the protocol on
stdin / stdout for driving it by hand.

## Status

Static analysis with the truth-table view, and a debugger: breakpoints,
run / continue / step / next, call stack, `eval` in the stopped frame,
runtime-defined subs. The debugger is `PERLDBf_LINE` plus a Rust `DB::DB`
XSUB in the worker: breakpoints set the breakpoint flag (`OPf_SPECIAL`) on
the statement's COP, exactly as `perl5db.pl` does through `%DB::dbline`,
and stepping uses `$DB::single`; nothing runs per statement otherwise.

Not yet: pausing a freely running program, conditional breakpoints,
op-level stepping, re-running without restarting, editing sources.
