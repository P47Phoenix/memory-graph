library shapes;

import 'dart:math' as math;
part 'shapes.g.dart';

/// A shape. /* nested */ still a comment { */
abstract interface class Shape {
  double get area;
  String describe() => '${runtimeType} with area ${area.toStringAsFixed(2)}';
}

@JsonSerializable()
final class Circle implements Shape {
  static const unit = 1.0;
  final double radius;
  String? _label;

  const Circle(this.radius);
  Circle.unit() : this(unit);
  factory Circle.fromJson(Map<String, dynamic> json) => _$CircleFromJson(json);

  @override
  double get area => math.pi * radius * radius;

  set label(String value) => _label = value;

  @override
  String describe() {
    return "Circle ${'r=${radius}'}";
  }

  bool operator ==(Object other) => other is Circle && other.radius == radius;

  Map<String, dynamic> toJson() => _$CircleToJson(this);
}

class Rect extends Shape with Comparable<Rect> {
  Rect(this.w, this.h) : assert(w >= 0), diagonal = math.sqrt(w * w + h * h) {
    _count++;
  }

  final double w, h;
  final double diagonal;
  static int _count = 0;
  void Function(Rect)? onTap;

  @override
  double get area => w * h;

  T fold<T>(T Function(double, double) f) => f(w, h);
}

enum Color with Named implements Comparable<Color> {
  red(0xFF0000),
  green(0x00FF00),
  blue(0x0000FF);

  const Color(this.rgb);
  final int rgb;
}

mixin Named {
  String get displayName => toString();
}

mixin class Logger {}

extension RectX on Rect {
  double get perimeter => 2 * (w + h);
}

extension on String {
  bool get isBlank => trim().isEmpty;
}

extension type Meters(double value) implements double {}

typedef Json = Map<String, dynamic>;
typedef void Callback(int code);

const defaultName = r'C:\shapes\';
final registry = <Shape>[];
late String mode;

void main() {
  void local() {}
  print('''
${registry.length} shapes
''');
}

(int, int) get origin => (0, 0);
