#!/usr/bin/env perl
# Loads code while running: a require inside a sub, a string eval that
# defines a named sub, and one that only has top-level code with an
# anonymous sub in it.
use strict;
use warnings;
use FindBin;

sub load_dyn {
    my ($n) = @_;
    print "loading\n";
    require "$FindBin::Bin/lib/Dyn.pm";
    return Dyn::twice($n);
}

my $named = <<'PERL';
sub evsub {
    my ($v) = @_;
    my $w = $v + 1;
    return $w * 2;
}
1;
PERL

my $plain = <<'PERL';
my $k = 3;
my $f = sub { my ($q) = @_; return $q + $k };
$f->(4);
PERL

print load_dyn(5), "\n";
eval $named or die $@;
print evsub(1), "\n";
my $r = eval $plain;
die $@ if $@;
print "$r\n";
