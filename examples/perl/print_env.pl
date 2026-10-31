#!/usr/bin/env perl
use strict;
use warnings;

# `perl-logicnav --env LOGICNAV_GREETING=hi examples/perl/print_env.pl`
print "greeting=", $ENV{LOGICNAV_GREETING} // "(unset)", "\n";
