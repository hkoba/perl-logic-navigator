# perl-logicnav

A GUI that loads a perl program into a real interpreter (`perl_parse`) and
shows, side by side:

- the **source** of the program and of every module it compiled,
- the **OpTree** of the sub under the cursor, in parse-tree order or in
  execution order,
- the **truth table** of any range of source lines you select, in a
  window of its own (as many as you like): the atomic conditions inside
  the range as columns, and for every assignment the statements executed
  on the way and where control leaves the range (`return` / `die` /
  `next` / `last`; a plain fall-through is left out), as `my $n = 0; for
  my $it (@items) { tally($it); ++$n }; return $n`. The statements every
  route starts with are shown once, over the column. A loop or `eval`
  body is shown in braces, filtered by the row's values of the
  conditions inside it; a statement whose condition is hidden is marked
  `?`.

Built on [libperl-rs](https://github.com/hkoba/libperl-rs) and
[LibPerlRs::Inspect](https://github.com/hkoba/perl-LibPerlRs-Inspect)
(`inspect-core` for the analysis, `inspect-capture` for the live OP
tree), with a [GPUI](https://crates.io/crates/gpui) front end.

## Usage

```sh
perl-logicnav some-program.pl args...
# environment for perl (repeatable); perl options go after `--`
perl-logicnav --env DEBUG=1 -- -Ilib -MDevel::Cover some-program.pl args...
# the session saved with ctrl-s (some-program.pl.logicnav.json): the same
# arguments and environment, the breakpoints, the truth-table windows
perl-logicnav --session some-program.pl
perl-logicnav --recent        # the session files used last
```

The program is compiled (BEGIN blocks and `use` run; the main body does
not) by `perl-logicnav-worker`, a separate process that embeds perl. The
program keeps its own stdin / stdout / stderr (shown in the console
panel); the GUI talks to the worker over a control socket.

| key / mouse | action |
|---|---|
| click a file or sub in the left panel | show it in the source view; a file lists its subs while unfolded (click a file name to fold / unfold it; a file shown by other means unfolds) |
| `up` / `down` | move the selection of the pane last clicked (its title is highlighted): the stack frame, the navigator row (a sub is shown as it is reached), the source line (`shift` extends the range), the OpTree row |
| `left` / `right` | navigator: fold / unfold the file (on a sub, `left` goes up to its file; on an unfolded file, `right` enters it); OpTree (tree order): collapse / expand (`left` on a leaf goes up to its parent) |
| `tab: N` chip in the source title, or `ctrl-shift-i` | tab width 4 → 2 → 8 |
| `ctrl-f`, type | filter the left panel by file name / sub name (`escape` clears, then leaves) |
| `libs (N)` at the top of the left panel | also list files from perl's library directories (`%Config`: privlib, archlib, site, vendor); hidden by default |
| click / shift-click / drag source lines | select a range |
| right-click the source, or `ctrl-shift-t` | open a truth-table window for the selected lines (the menu also offers the `by expression` / `by variable` condition identity, and a breakpoint on the line) |
| click an op in the OpTree | highlight its source line (and vice versa) |
| `ctrl-t` | OpTree: tree order ⇄ execution order |
| `ctrl-o`, `ctrl-p` | show / hide the OpTree, the program output |
| double-click an op (tree mode) | collapse / expand |
| `escape` | clear the selection (and close the menu) |
| hover the `⟨…⟩` at the end of a sub's first line | the sub's arguments, read off its whole body: `⟨$self, %args{foo = "dflt", bar, baz?}⟩` lists the positional parameters (`$x = 'd'` a default, `$x?` taken on some paths only), a hash parameter with the keys read through it (`?` optional, `= d` with a default), `→ other(@_)` where the rest is passed on, `⟪helper⟫` the helper the arguments go through, `2..2` an enforced count. The tooltip adds each parameter's slots (`$_[0]`, `$_[-1]`, `@_[1..]`), lines, checks and notes |
| hover a `!` / `?` in front of a line | a call on that line does not fit its callee's arguments (`!`: too few / too many, a key the callee never reads, a required key missing) or could not be checked (`?`: it passes its own `@_` on). The callee is a named sub or a method resolved through the class's `@ISA` (`$self->m` in the sub's own package); the calls of the sub shown are checked, nothing else |
| `save session` chip in the source title, or `ctrl-s` | save the session as `<script>.logicnav.json` next to the script (never done on its own): perl's arguments and `--env`, the working directory, the breakpoints and the truth-table windows with their column states. `--session` restores it; a line that moved is found again by its text, and a breakpoint in a file the program `require`s or `eval`s while running is placed when that code is compiled (shown as `○` until then). The line the program was stopped at is saved too: the next run stops there once more, which is when a truth table saved in an anonymous sub of a string eval can open (the worker knows such a sub only while it is on the stack) |
| `ctrl-q` | quit (closing the main window quits too) |

### In a truth-table window

| key / mouse | action |
|---|---|
| click a column header, or a chip in the `fixed:` / `hidden:` bands | cycle the condition: all rows → `T` only → `F` only → hidden (rows with the same values of the other conditions merge; the outcome cell lists the paths they reach, `#1 \| #3`) |
| `ctrl`-click a column header | show the condition's line in the source |
| hover a column header | the full condition text and its line |
| click a row | colour its outcome, condition and statement lines in the source; the statements are listed under the table, nested under their loop / `eval` header |
| `outcome:` chip | the cells show the route's statements and the outcome (`trace`) or the outcome alone, `#i Lnn return …` (`exit`) |
| `cells:` chip | the cells spell the condition / `¬`condition (the default when the headers fit) or `T` / `F` |
| `conds:` chip, or `ctrl-i` | how conditions are identified: `strict` (the same value: a reassignment keeps tests apart, `defined($x = f())` ≡ a later `defined($x)`), `by expression` (reassignments ignored; an assignment is the expression as written), `by variable` (an assignment stands for its variable) |
| `escape` | deselect the row |
| `ctrl-w` | close the window |

### Running the program (debugger)

| key / mouse | action |
|---|---|
| click a line's gutter, or `F9` on the selected line | set / clear a breakpoint (it lands on the next line that starts a statement) |
| `F5` | run the program; at a stop: continue |
| `F11` | step into the next statement (from `loaded`: start and stop at the first one) |
| `F10` | step over: next statement at the same or a shallower sub depth |
| `ctrl-e`, type, `enter` | `eval` a perl expression in the worker; the result goes to the console. At a stop the expression sees the stopped statement's lexicals, so `$y` or `classify(1, 0)` work there |
| click a reference in a result (`▸`) | list its elements under it, a hundred at a time (`… N more` fetches the next); the elements are references too, so a structure can be followed down. Click again to fold. A reference to something already open above is marked `(cycle)` |
| drag the `Program output` title | resize the console |

Every panel has a scrollbar at its right edge (gpui draws none of its
own): drag the thumb or click the track to jump.

### Settings

`~/.config/perl-logicnav/config.json` (`$XDG_CONFIG_HOME`) is written
whenever one of these changes: the tab width, which panels are shown and
the console's height, the `libs` toggle, the main window's size, the
`outcome:` / `cells:` chips as the defaults for new truth-table windows,
and the sessions used last. Two settings are only edited in the file:

- `show_signatures` (true): the argument hints and call marks in the source.
- `symexec_helpers`: the subs the argument analysis follows into instead of
  treating them as opaque calls, so that a sub reading its arguments through
  a helper gets the helper's spec. Default: `CGI::Util::rearrange`,
  `MOP4Import::Opts::m4i_args`, `Smart::Args::args`, `Smart::Args::args_pos`;
  the other subs of a listed sub's package are followed too. The analysis
  runs the bodies symbolically over `@_`, so a helper of your own works as
  well: `examples/perl/signatures.pl` has `take_opts_args`, and with
  `main::take_opts_args` added here `take_opts` reads
  `⟪take_opts_args⟫ ⟨$self, $opts{verbose}, @rest⟩` instead of nothing.

A result shows what the value is, not what it stringifies to: `42`, a
bare string, `undef`, or `Foo=HASH(0x…) {a: 1, b: […]}` with one level of
preview. The worker keeps every reference it has shown alive (one
reference count, released when the console line is gone), so an object
can be inspected after the frame that made it has returned, and its
`DESTROY` waits that long. Nothing in the program runs for a
description: overloaded stringification is not called, tied containers
show as `tied ARRAY` and are not walked, a tied scalar as `tied SCALAR`.
Hash keys are listed in byte order.

A stop highlights the line, selects its op in the OpTree and switches the
source / OpTree to the sub it is in (anonymous and string-eval'd subs
included: their source comes from the interpreter). The toolbar shows the
innermost frame, and the stack appears above the navigator: the stop
first, then each caller at its call site; click a frame (or walk them
with `up` / `down`) to show it. Subs defined while running (string evals) appear in the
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

## Install

The GUI starts the worker from `$LOGICNAV_WORKER`, or else from the
binary named `perl-logicnav-worker` next to its own executable, so
install both into the same `bin`:

```sh
cargo install --locked --path crates/perl-logicnav-worker
cargo install --locked --path crates/perl-logicnav
perl-logicnav script.pl
```

`--locked` keeps the versions in `Cargo.lock`; without it `cargo install`
resolves the newest dependencies, and a newer `libc` no longer builds the
`xattr 0.2` that gpui pulls in (`cannot find value ENOATTR`).
`cargo install` builds the release profile into `target/release`.
`PERL=/path/to/perl cargo install --locked --path crates/perl-logicnav-worker`
binds the worker to that perl; `--root DIR` installs under `DIR/bin`;
`--force` reinstalls after a change. The Inspect checkout next to this
one stays a build-time dependency.

## Status

Static analysis with the truth-table view and the argument hints, and a
debugger: breakpoints,
run / continue / step / next, call stack, `eval` in the stopped frame,
runtime-defined subs. The debugger is `PERLDBf_LINE` plus a Rust `DB::DB`
XSUB in the worker: breakpoints set the breakpoint flag (`OPf_SPECIAL`) on
the statement's COP, exactly as `perl5db.pl` does through `%DB::dbline`,
and stepping uses `$DB::single`; nothing runs per statement otherwise.

The argument analysis (`inspect-core`'s `symexec` / `argspec` passes)
reads a sub's whole body symbolically: `shift` / `pop` / `splice`, `my
(...) = @_`, `$_[n]`, `foreach (@_)`, `%args` and `$opts->{k}` keys,
defaults, `croak unless @_ == 2`, calls that pass `@_` on, and the
listed helpers inlined. Call checks only report what is certain (a
constant count outside the bounds, a constant key never read); `f(@list)`
is not judged. They cover the calls of the sub shown, not the program:
a checker of every call, dynamic code included, is a separate tool to come.

Not yet: pausing a freely running program, conditional breakpoints,
op-level stepping, re-running without restarting, editing sources.
