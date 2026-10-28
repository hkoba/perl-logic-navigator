#!/usr/bin/env perl
use strict;
use warnings;

sub validate {
    my ($req) = @_;
    return "no user" unless defined(my $user = $req->{user});
    return "short" if length($user) < 8;
    return "long" if length($user) >= 8 && $req->{strict};
    return "anon" unless defined($user);
    $user = lc $user;
    return "root" if $user eq "root";
    return "ok";
}

print validate({ user => "somebody", strict => 0 }), "\n";
