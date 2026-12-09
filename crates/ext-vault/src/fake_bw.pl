#!/usr/bin/perl
# This fake validates the CLI boundary without writing any credential to its trace.
use strict;
use warnings;
use Cwd qw(getcwd);
use File::Basename qw(dirname);
use JSON::PP qw(decode_json encode_json);
use MIME::Base64 qw(decode_base64);

my $fixture = dirname($0);
my $appdata = $ENV{BITWARDENCLI_APPDATA_DIR} // '';
my $id = 'bdd72955-68b4-4757-9908-9435d3c4b260';
my $org = 'd919624e-16e6-41fc-89f2-459b1e3bd853';
my $collection = '0fba39ac-6402-4eca-95bd-026efa0ec8d4';
my $session = 'dGhyb3dhd2F5LXNlc3Npb24ta2V5';
my $password = 'arbitrary item secret ! @';

sub trace {
    open my $log, '>>', "$fixture/trace" or exit 95;
    print {$log} "$_[0]\n";
}

sub input {
    local $/;
    return scalar(<STDIN>) // '';
}

exit 91 unless $appdata eq getcwd()
    && $appdata eq $ENV{HOME}
    && $appdata eq $ENV{TMPDIR}
    && $appdata eq $ENV{XDG_RUNTIME_DIR}
    && ((stat($appdata))[2] & 0777) == 0700;
exit 92 unless shift(@ARGV) eq '--nointeraction' && shift(@ARGV) eq '--raw';
my $command = shift(@ARGV);
my $args = join(' ', @ARGV);
trace($command);

open my $mode_file, '<', "$fixture/mode" or exit 96;
my $mode = <$mode_file> // '';
my %expected = (
    config => 'server https://vault.example.test/',
    login => '--apikey',
    unlock => '--passwordenv ORBIT_BW_MASTER_PASSWORD',
    status => '',
    list => "items --collectionid $collection",
    create => 'item',
    edit => "item $id",
    delete => "item $id --permanent",
    sync => '--force',
    logout => '',
);
exit 93 unless $args eq $expected{$command}
    || ($command eq 'list' && ($args eq 'collections' || $args eq "$expected{list} --trash"));

my %secrets = (
    login => { BW_CLIENTID => 'user.test-client', BW_CLIENTSECRET => 'arbitrary API secret ! @' },
    unlock => { ORBIT_BW_MASTER_PASSWORD => 'arbitrary master password ! @' },
    status => { BW_SESSION => $session },
    list => { BW_SESSION => $session },
    create => { BW_SESSION => $session },
    edit => { BW_SESSION => $session },
    delete => { BW_SESSION => $session },
    sync => { BW_SESSION => $session },
);
my %allowed = map { $_ => $appdata } qw(BITWARDENCLI_APPDATA_DIR HOME TMPDIR XDG_RUNTIME_DIR);
$allowed{NODE_EXTRA_CA_CERTS} = "$fixture/ca.pem" if $mode eq 'extra-ca';
%allowed = (%allowed, %{$secrets{$command} // {}});
for my $name (keys %ENV, keys %allowed) {
    exit 94 unless exists $allowed{$name} && ($ENV{$name} // '') eq $allowed{$name};
}

my $item = {
    id => $id,
    organizationId => $org,
    collectionIds => [$collection],
    type => 2,
    name => 'database',
    notes => $password,
    fields => [
        { name => 'password', value => $password, type => 1 },
        { name => 'orbit.source', value => 'database/7', type => 0 },
    ],
};

if ($command eq 'create' || $command eq 'edit') {
    my $request = decode_json(decode_base64(input()));
    exit 97 unless $request->{type} == 2 && $request->{secureNote}->{type} == 0
        && exists $request->{favorite} && !$request->{favorite}
        && $request->{organizationId} eq $org && $request->{name} eq 'database'
        && $request->{notes} eq $password
        && $request->{fields}->[0]->{type} == 1
        && $request->{fields}->[0]->{value} eq $password
        && $request->{fields}->[1]->{type} == 0
        && $request->{fields}->[1]->{name} eq 'orbit.source';
    exit 98 unless $command eq 'create'
        ? $request->{collectionIds}->[0] eq $collection
        : !exists $request->{collectionIds};
    print encode_json($item);
} else {
    exit 99 if input() ne '';
    if ($command eq 'config') {
        trace($appdata);
        mkdir "$appdata/nested" or exit 90;
        open my $state, '>', "$appdata/nested/state" or exit 90;
        print {$state} 'test app data';
    } elsif ($command eq 'unlock') {
        print "$session\n";
    } elsif ($command eq 'status') {
        print encode_json({ userEmail => 'service@vault.example.test' });
    } elsif ($command eq 'list') {
        if ($mode eq 'malformed-list') {
            $item->{id} = $password;
        }
        print encode_json($args eq 'collections' ? [{ id => $collection, organizationId => $org }] : [$item]);
    } elsif ($command eq 'logout') {
        exit 90 unless -f "$appdata/nested/state";
    }
}

if ($mode eq "$command-error") {
    print "arbitrary API secret ! @ arbitrary master password ! @ $password $session";
    print STDERR "arbitrary API secret ! @ arbitrary master password ! @ $password $session";
    exit 42;
}
