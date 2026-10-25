#!/usr/bin/env perl
use strict;
use warnings;

sub classify {
    my ($x, $y) = @_;
    return "none" unless $x;
    log_it("go");
    if ($y) {
        note();
        return "both";
    }
    done();
    return "x-only";
}

sub log_it { print "log: $_[0]\n" }
sub note   { print "note\n" }
sub done   { print "done\n" }

my $anon = sub {
    my ($z) = @_;
    return $z // 0;
};

print classify(@ARGV), "\n";
print $anon->(undef), "\n";
