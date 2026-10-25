package Shop;
use strict;
use warnings;

# Price with discount rules; a small decision procedure to read as a table.
sub price {
    my ($item, $qty, $member) = @_;
    die "no item" unless $item;
    my $base = $item->{price} * $qty;
    if ($member && $qty >= 10) {
        return $base * 0.8;
    } elsif ($member) {
        return $base * 0.9;
    }
    return $base if $qty < 10;
    return $base * 0.95;
}

sub in_stock {
    my ($item, $qty) = @_;
    return defined $item->{stock} && $item->{stock} >= $qty;
}

1;
