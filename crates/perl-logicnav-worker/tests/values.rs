//! `eval_string` results as values: references become handles that
//! `expand_value` lists (paged), `release_values` drops; nothing in the
//! program runs for a description (overloading, tie).

mod common;

use common::Worker;
use logicnav_protocol::*;
use serde_json::Value;

const PROG: &str = r#"
use strict; use warnings;
use Tie::Array; use Tie::Scalar;
sub classify { 1 }
package Foo; sub DESTROY { print "bye\n" }
package Ov; use overload '""' => sub { die "no stringify\n" };
package main;
1;
"#;

fn eval(w: &mut Worker, code: &str) -> PerlValue {
    let r: EvalResult = w.ok(Call::EvalString(EvalStringParams { code: code.into() }));
    assert_eq!(r.error, None, "{code}");
    assert_eq!(r.values.len(), 1, "{code}: {:?}", r.values);
    r.values.into_iter().next().unwrap()
}

fn handle(v: &PerlValue) -> u64 {
    match v {
        PerlValue::Ref { handle, .. } => *handle,
        other => panic!("not a reference: {other:?}"),
    }
}

fn addr(v: &PerlValue) -> u64 {
    match v {
        PerlValue::Ref { addr, .. } => *addr,
        other => panic!("not a reference: {other:?}"),
    }
}

fn expand(w: &mut Worker, v: &PerlValue, offset: usize, limit: usize) -> ExpandResult {
    w.ok(Call::ExpandValue(ExpandValueParams { handle: handle(v), offset, limit }))
}

fn num(t: &str) -> PerlValue {
    PerlValue::Num { text: t.into() }
}

fn string(t: &str) -> PerlValue {
    PerlValue::Str { text: t.into() }
}

#[test]
fn references_are_handles_that_expand() {
    let mut w = Worker::start(&["-e", PROG]);
    let load: LoadResult = w.ok(Call::Load(LoadParams::default()));
    assert_eq!(load.rc, 0);

    // plain scalars
    assert_eq!(eval(&mut w, "42"), num("42"));
    assert_eq!(eval(&mut w, "1.5"), num("1.5"));
    assert_eq!(eval(&mut w, "\"a\""), string("a"));
    assert_eq!(eval(&mut w, "\"42\""), string("42"), "a string of digits stays a string");
    assert_eq!(eval(&mut w, "undef"), PerlValue::Undef);
    assert_eq!(eval(&mut w, "\"\\x{e9}\""), string("é"), "latin-1 bytes");
    assert_eq!(eval(&mut w, "\"\\x{3042}\""), string("あ"), "utf8");

    // a hash of an array of a hash: one level per expand, keys sorted
    let h = eval(&mut w, "{c => undef, a => [1, {b => 2}]}");
    let PerlValue::Ref { reftype, class, len, preview, sub_ref, .. } = &h else { panic!("{h:?}") };
    assert_eq!((reftype.as_str(), class.as_deref(), *len, sub_ref), ("HASH", None, Some(2), &None));
    assert_eq!(preview, "{a: […], c: undef}");
    assert!(h.display().starts_with("HASH(0x"), "{}", h.display());
    assert!(h.expandable());
    let e = expand(&mut w, &h, 0, 100);
    assert_eq!(e.total, 2);
    let keys: Vec<&str> = e.entries.iter().map(|x| x.key.as_str()).collect();
    assert_eq!(keys, ["a", "c"]);
    assert_eq!(e.entries[1].value, PerlValue::Undef);
    let a = &e.entries[0].value;
    let PerlValue::Ref { reftype, len, preview, .. } = a else { panic!("{a:?}") };
    assert_eq!((reftype.as_str(), *len, preview.as_str()), ("ARRAY", Some(2), "[1, {…}]"));
    let ea = expand(&mut w, a, 0, 100);
    assert_eq!(ea.total, 2);
    assert_eq!((ea.entries[0].key.as_str(), &ea.entries[0].value), ("0", &num("1")));
    let PerlValue::Ref { preview, .. } = &ea.entries[1].value else { panic!() };
    assert_eq!(preview, "{b: 2}");
    // a value is described, not stringified
    assert_eq!(eval(&mut w, "[\"x\\ny\", 2]").display().split_once(' ').unwrap().1, "[\"x\\ny\", 2]");

    // blessed: the class; releasing the last count runs DESTROY
    let o = eval(&mut w, "bless {x => 1}, 'Foo'");
    let PerlValue::Ref { class, preview, .. } = &o else { panic!() };
    assert_eq!((class.as_deref(), preview.as_str()), (Some("Foo"), "{x: 1}"));
    assert!(o.display().starts_with("Foo=HASH(0x"), "{}", o.display());
    let r: Value = w.ok(Call::ReleaseValues(ReleaseValuesParams { handles: vec![handle(&o)] }));
    assert_eq!(r, Value::Null);
    let out = w.stdout_until(|o| o.contains("bye"));
    assert_eq!(out, "bye\n");
    let err = w
        .call(Call::ExpandValue(ExpandValueParams { handle: handle(&o), offset: 0, limit: 1 }))
        .unwrap_err();
    assert!(err.contains("unknown value handle"), "{err}");
    // releasing an unknown handle is not an error
    let _: Value = w.ok(Call::ReleaseValues(ReleaseValuesParams { handles: vec![999_999] }));

    // an object whose stringification dies: never called
    let ov = eval(&mut w, "bless {}, 'Ov'");
    let PerlValue::Ref { class, preview, .. } = &ov else { panic!() };
    assert_eq!((class.as_deref(), preview.as_str()), (Some("Ov"), "{}"));
    assert_eq!(expand(&mut w, &ov, 0, 10).total, 0);

    // a cycle: the child is the parent
    let c = eval(&mut w, "do { my $c = {}; $c->{self} = $c; $c }");
    let e = expand(&mut w, &c, 0, 10);
    assert_eq!(e.entries[0].key, "self");
    assert_eq!(addr(&e.entries[0].value), addr(&c));

    // code: named with its lines, anonymous with its place; no elements
    let code = eval(&mut w, "\\&classify");
    let PerlValue::Ref { reftype, preview, sub_ref, len, .. } = &code else { panic!() };
    assert_eq!((reftype.as_str(), *len), ("CODE", None));
    assert_eq!(preview, "main::classify (-e:4-4)");
    assert_eq!(sub_ref, &Some(SubRef::Named { name: "main::classify".into() }));
    assert!(!code.expandable());
    assert!(w
        .call(Call::ExpandValue(ExpandValueParams { handle: handle(&code), offset: 0, limit: 1 }))
        .unwrap_err()
        .contains("no elements"));
    let anon = eval(&mut w, "sub { 1 }");
    let PerlValue::Ref { preview, sub_ref, .. } = &anon else { panic!() };
    assert!(preview.starts_with("sub {...} at (eval "), "{preview}");
    assert!(matches!(sub_ref, Some(SubRef::Cv { .. })));

    // a glob: its slots
    let g = eval(&mut w, "\\*STDOUT");
    let PerlValue::Ref { reftype, preview, .. } = &g else { panic!() };
    assert_eq!((reftype.as_str(), preview.as_str()), ("GLOB", "*main::STDOUT"));
    let e = expand(&mut w, &g, 0, 10);
    let io = e.entries.iter().find(|x| x.key == "IO").expect("IO slot");
    let PerlValue::Ref { reftype, class, preview, .. } = &io.value else { panic!() };
    assert_eq!((reftype.as_str(), class.as_deref(), preview.as_str()), ("IO", Some("IO::File"), "fileno 1"));
    assert_eq!(eval(&mut w, "*STDERR"), PerlValue::Other { text: "*main::STDERR".into() }, "a bare glob");

    // a regexp
    let re = eval(&mut w, "qr/x/i");
    let PerlValue::Ref { reftype, class, preview, .. } = &re else { panic!() };
    assert_eq!((reftype.as_str(), class.as_deref(), preview.as_str()), ("REGEXP", Some("Regexp"), "(?^i:x)"));

    // paging a big array
    let big = eval(&mut w, "[1..300]");
    let PerlValue::Ref { len, preview, .. } = &big else { panic!() };
    assert_eq!((*len, preview.as_str()), (Some(300), "[1, 2, 3, 4, 5, …]"));
    let p0 = expand(&mut w, &big, 0, 100);
    assert_eq!((p0.entries.len(), p0.total), (100, 300));
    assert_eq!((p0.entries[0].key.as_str(), &p0.entries[0].value), ("0", &num("1")));
    let p2 = expand(&mut w, &big, 200, 100);
    assert_eq!(p2.entries.len(), 100);
    assert_eq!((p2.entries[0].key.as_str(), &p2.entries[0].value), ("200", &num("201")));
    let p3 = expand(&mut w, &big, 300, 100);
    assert_eq!((p3.entries.len(), p3.total), (0, 300));
    // a hole in an array is undef
    let holes = eval(&mut w, "do { my @a; $a[2] = 1; \\@a }");
    let e = expand(&mut w, &holes, 0, 10);
    assert_eq!(e.entries.iter().map(|x| x.value.clone()).collect::<Vec<_>>(), [PerlValue::Undef, PerlValue::Undef, num("1")]);

    // scalar and ref-to-ref: the referent under `$$`
    let s = eval(&mut w, "\\\"x\"");
    let PerlValue::Ref { reftype, preview, .. } = &s else { panic!() };
    assert_eq!((reftype.as_str(), preview.as_str()), ("SCALAR", "\\\"x\""));
    let e = expand(&mut w, &s, 0, 10);
    assert_eq!((e.total, e.entries[0].key.as_str(), &e.entries[0].value), (1, "$$", &string("x")));
    let rr = eval(&mut w, "\\\\1");
    let PerlValue::Ref { reftype, preview, .. } = &rr else { panic!() };
    assert_eq!((reftype.as_str(), preview.as_str()), ("REF", "\\\\1"));
    let e = expand(&mut w, &rr, 0, 10);
    let PerlValue::Ref { reftype, .. } = &e.entries[0].value else { panic!() };
    assert_eq!(reftype, "SCALAR");

    // tied containers are not walked
    let t = eval(&mut w, "do { tie my @t, 'Tie::StdArray'; \\@t }");
    let PerlValue::Ref { len, preview, .. } = &t else { panic!() };
    assert_eq!((*len, preview.as_str()), (None, "tied ARRAY"));
    assert!(!t.expandable());
    assert!(w
        .call(Call::ExpandValue(ExpandValueParams { handle: handle(&t), offset: 0, limit: 1 }))
        .unwrap_err()
        .contains("tied"));
    // (a tied scalar's value is copied out of a `do`; its referent is not)
    let ts = eval(&mut w, "do { tie my $s, 'Tie::StdScalar'; \\$s }");
    let e = expand(&mut w, &ts, 0, 10);
    assert_eq!(e.entries[0].value, PerlValue::Other { text: "tied SCALAR".into() });

    // call_sub results stay text; a reference in them has no handle
    let r: CallSubResult = w.ok(Call::CallSub(CallSubParams { name: "main::classify".into(), args: vec![] }));
    assert_eq!(r.values, ["1"]);

    // shutdown with handles outstanding
    assert_eq!(w.call(Call::Shutdown).unwrap(), Value::Null);
    assert!(w.child.wait().expect("wait").success());
}
