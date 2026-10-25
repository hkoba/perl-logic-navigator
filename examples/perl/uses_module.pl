#!/usr/bin/env perl
use strict;
use warnings;
use FindBin;
use lib "$FindBin::Bin/lib";
use Shop;

my $item = { name => "widget", price => 3, stock => 20 };
for my $qty (1, 10) {
    next unless Shop::in_stock($item, $qty);
    printf "%d x %s = %.2f\n", $qty, $item->{name}, Shop::price($item, $qty, @ARGV);
}
