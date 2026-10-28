#!/usr/bin/env perl
use strict;
use warnings;

sub check {
    my ($r) = @_;
    return "skip" if !$r->{active} || $r->{deleted};
    return "admin" if $r->{admin} && ($r->{role} eq 'root' || $r->{sudo});
    if ($r->{age} < 18 && !$r->{parent_ok}) {
        return "minor";
    }
    return "paid" if $r->{paid} || $r->{trial} && $r->{days} < 30;
    return "blocked" if $r->{strikes} > 3 or $r->{banned};
    return "ok";
}

print check({ active => 1, paid => 1, age => 30, strikes => 0 }), "\n";
