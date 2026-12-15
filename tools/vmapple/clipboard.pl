#!/usr/bin/perl
# Run as the logged-in user. No shell commands are constructed from clipboard data.
use strict;
use warnings;
use IO::Select;
use Fcntl qw(O_RDWR O_NOCTTY);

$ENV{LC_ALL} = 'en_US.UTF-8';
my $limit = 16 * 1024 * 1024;
sysopen(my $port, '/dev/cu.com.redhat.spice.0', O_RDWR | O_NOCTTY) or die "open agent port: $!";
{
    open(STDIN, '<&', $port) or die $!;
    system('/bin/stty', 'raw', '-echo') == 0 or die "configure agent port";
}
my $watch = <<'JS';
ObjC.import("AppKit");
var pb = $.NSPasteboard.generalPasteboard, generation = pb.changeCount;
while (true) {
    $.NSThread.sleepForTimeInterval(0.4);
    if (generation != pb.changeCount) {
        generation = pb.changeCount;
        $.NSFileHandle.fileHandleWithStandardOutput.writeData($("!").dataUsingEncoding(4));
    }
}
JS
open(my $changes, '-|', '/usr/bin/osascript', '-l', 'JavaScript', '-e', $watch) or die $!;
my $events = IO::Select->new($changes, $port);

sub message {
    my ($type, $body) = @_;
    my $msg = pack('V5', 1, $type, 0, 0, length($body)) . $body;
    while (length $msg) {
        my $chunk = substr($msg, 0, 2040, '');
        my $out = pack('V2', 1, length($chunk)) . $chunk;
        while (length $out) {
            my $n = syswrite($port, $out) or die "write agent port: $!";
            substr($out, 0, $n, '');
        }
    }
}

sub announce {
    # CLIPBOARD, CLIPBOARD_BY_DEMAND and GUEST_LINEEND_LF. Single selection.
    message(6, pack('V2', shift, 0x128));
}

my ($text, $received, $requested);
sub changed {
    open(my $paste, '-|', '/usr/bin/pbpaste', '-Prefer', 'txt') or die $!;
    my $value = '';
    while (length($value) <= $limit && read($paste, my $part, 65536)) {
        $value .= $part;
    }
    close($paste);
    return if defined($received) && $received eq $value;
    undef $received;
    undef $requested;
    if (length($value) && length($value) <= $limit) {
        $text = $value;
        message(7, pack('V', 1));
    } else {
        undef $text;
        message(9, '');
    }
}

sub handle {
    my ($type, $body) = @_;
    my @fields = unpack('V*', substr($body, 0, 1024));
    if ($type == 6) {
        announce(0) if $fields[0];
    } elsif ($type == 7) {
        undef $text;
        $requested = grep { $_ == 1 } @fields;
        message(8, pack('V', 1)) if $requested;
    } elsif ($type == 8) {
        message(4, defined($text) && $fields[0] == 1 ? pack('V', 1) . $text : pack('V', 0));
    } elsif ($type == 4 && $requested) {
        undef $requested;
        return unless $fields[0] == 1;
        $received = substr($body, 4);
        open(my $copy, '|-', '/usr/bin/pbcopy') or die $!;
        print {$copy} $received;
        close($copy);
    } elsif ($type == 9 || $type == 13) {
        undef $requested;
    }
}

announce(1);
my ($input, $msg) = ('', '');
while (my @ready = $events->can_read()) {
    for my $fh (@ready) {
        sysread($fh, my $data, 8192) or die "agent disconnected";
        if ($fh == $changes) { changed(); next; }
        $input .= $data;
        while (length($input) >= 8) {
            my ($id, $size) = unpack('V2', $input);
            die "bad SPICE chunk" unless $id == 1 && $size <= 2040;
            last if length($input) < 8 + $size;
            $msg .= substr($input, 8, $size);
            substr($input, 0, 8 + $size, '');
            next if length($msg) < 20;
            my ($version, $type, undef, undef, $length) = unpack('V5', $msg);
            die "bad SPICE message" unless $version == 1 && $length <= $limit + 8;
            next if length($msg) < 20 + $length;
            handle($type, substr($msg, 20, $length));
            substr($msg, 0, 20 + $length, '');
        }
    }
}
