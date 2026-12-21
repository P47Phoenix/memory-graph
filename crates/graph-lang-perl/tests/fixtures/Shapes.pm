package Shapes::Shape;
use strict;
use warnings;

our $VERSION = '1.00';
our @ISA = qw(Exporter);
use constant PI => 4 * atan2(1, 1);
use constant {
    RED   => 'red',
    GREEN => "green",
};

=head1 NAME

Shapes::Shape - sub fake { } in POD, and isn't a problem

=cut

sub new {
    my ($class, %args) = @_;
    my $self = { name => $args{name} // 'shape', sides => $args{sides} || 0 };
    return bless $self, $class;
}

sub area : lvalue { 0 }

sub describe($self, $prefix = '') {
    my $text = sprintf "%s%s has %d sides", $prefix, $self->{name}, $self->{sides};
    $text =~ s{\s+}{ }g;
    $text =~ tr/a-z/A-Z/ if $self->{loud};
    return $text . " }";
}

sub matches {
    my ($self, $re) = @_;
    return $self->{name} =~ m/^$re$/ ? 1 : 0;
}

package Shapes::Circle {
    use parent -norequire, 'Shapes::Shape';

    sub radius ($$) { $_[0]{radius} }

    sub area {
        my $self = shift;
        my $r = $self->radius;
        return PI * $r ** 2 / 1;
    }

    sub report {
        print <<"EOT";
Circle of radius @{[ $_[0]->radius ]} }
EOT
        print <<~'RAW';
            sub nope { $x }
            RAW
    }
}

sub Shapes::Shape::extra { 1 }

package main;

sub helper { my @l = split /,/, shift; return scalar @l }

1;

__END__
sub after_end { }
