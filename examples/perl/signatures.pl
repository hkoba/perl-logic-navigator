#!/usr/bin/env perl
# Argument specs and call checks: select a sub to see how it takes its
# arguments at the end of its first line; a `!` in front of a line marks
# a call that does not fit its callee (hover it).
use strict;
use warnings;
use Carp;

sub mysum {
    my $sum = shift;
    foreach my $val (@_) {
        $sum += $val;
    }
    $sum
}

sub opts {
    my ($self, %args) = @_;
    my $x = $args{foo} // 'dflt';
    my $y = $args{bar};
    return "$x/$y" . (exists $args{baz} ? '+' : '');
}

sub pair {
    return $_[0] + $_[1];
}

sub strict2 {
    croak 'usage: strict2(a, b)' unless @_ == 2;
    my ($a, $b) = @_;
    $a * $b
}

sub fwd {
    my $self = shift;
    other(@_);
}

sub other {
    my ($first, $second) = @_;
    "$first+$second"
}

# An argument helper in the style of MOP4Import::Opts::m4i_args:
# `take_opts` reads ($self, $opts, @rest) through it. Add
# `main::take_opts_args` to `symexec_helpers` in the settings and the
# hint of `take_opts` follows the helper.
sub take_opts_args {
    my $opts = ref $_[1] eq 'HASH' ? $_[1] : {};
    ($_[0], $opts, @_[2 .. $#_]);
}

sub take_opts {
    my ($self, $opts, @rest) = take_opts_args(@_);
    $opts->{verbose} ? scalar(@rest) : 0
}

my @list = (1, 2, 3);
print mysum(1, 2, 3), "\n";
print mysum(@list), "\n";                      # length unknown: nothing to report
print opts('me', foo => 1, bar => 2), "\n";
print opts('me', baz => 1, qux => 2), "\n";    # qux: not read by opts; bar: required
print pair(1, 2), "\n";
print pair(1, 2, 3), "\n";                     # `$_[1]` bounds nothing: no finding
print other(1, 2, 3), "\n";                    # one too many
print strict2(2, 3), "\n";
eval { strict2(1) };                           # one too few: croaks
print "strict2(1): $@" if $@;
print fwd('x', 1, 2), "\n";                    # passes the rest on: not checked
print take_opts('me', { verbose => 1 }, 'a', 'b'), "\n";
