#!/usr/bin/env perl
# Anonymous subs made by string eval, each in a package the eval
# declares: the same code twice, told apart only by the package.
use strict;
use warnings;

my %handler;
for my $pkg (qw(Alpha Beta)) {
    $handler{$pkg} = eval "package $pkg;\nsub {\n    my (\$x) = \@_;\n    if (\$x > 1) {\n        return 'big';\n    }\n    return 'small';\n}\n" or die $@;
}
print $handler{Alpha}->(2), " ", $handler{Beta}->(1), "\n";
