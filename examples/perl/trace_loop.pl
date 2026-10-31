#!/usr/bin/env perl
use strict;
use warnings;

# A full trace: statements before the first branch, a loop whose body
# branches, and an eval block.
sub count {
    my ($x, @items) = @_;
    setup();
    return 0 unless $x;
    my $n = 0;
    for my $it (@items) {
        next unless $it;
        tally($it);
        last if $it eq "stop";
        $n++;
    }
    eval { risky() };
    return $n;
}

sub setup { print "setup\n" }
sub tally { print "tally: $_[0]\n" }
sub risky { die "risky\n" if $ENV{RISKY} }

print count(@ARGV), "\n";
