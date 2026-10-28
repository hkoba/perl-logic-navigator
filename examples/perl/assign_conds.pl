#!/usr/bin/env perl
use strict;
use warnings;

sub classify {
    my ($x);
    if (defined($x = source_a()) and $x >= 3) {
        return "a";
    } elsif (defined($x = source_b()) and $x < 3) {
        return "b";
    }
    return "c";
}

sub source_a { 5 }
sub source_b { 1 }

print classify(), "\n";
