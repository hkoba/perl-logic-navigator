use strict; use warnings;
package Foo; sub new { bless {name => "foo", items => [1..3]}, shift } sub DESTROY { print "bye\n" }
package main;
sub f { 1 }
my $data = { c => undef, a => [1, { b => 2 }], s => "str\n", obj => Foo->new, code => \&f, re => qr/x/i, big => [1..250] };
$data->{self} = $data;
print "ready\n";
1;
