#!/usr/bin/env perl
# Subs made from the same template by string eval: one while compiling
# (BEGIN), one while running. Their code is the same; only the name and
# the eval differ.
use strict;
use warnings;

sub make {
    my ($name) = @_;
    my $code = "sub $name {\n"
        . "    my (\$x) = \@_;\n"
        . "    if (\$x) {\n"
        . "        return \"yes\";\n"
        . "    }\n"
        . "    return \"no\";\n"
        . "}\n1;\n";
    eval $code or die $@;
}

BEGIN { make("early") }
make("late");
print early(1), " ", late(0), "\n";
