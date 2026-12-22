#!/usr/bin/env groovy
package shapes.core

import groovy.transform.CompileStatic
import groovy.transform.Field

/**
 * Shapes: a fixture with one of everything { " '
 */
@CompileStatic
abstract class Shape implements Comparable<Shape> {
    static final double PI = 3.14159
    private String label = "shape ${-> name()} }"
    protected List<String> tags = []
    def owner

    Shape(String label) {
        this.label = label
    }

    abstract double area()

    String describe() {
        def pattern = ~/^\w+ {\d+}$/
        return "${label}: ${area() / 2} { ${tags.collect { it + "}" }.join(',')}"
    }

    @Override
    int compareTo(Shape other) { area() <=> other.area() }

    static <T extends Shape> T largest(List<T> all) {
        all.max { it.area() }
    }

    def "area is never negative"() {
        assert area() >= 0
    }
}

class Circle extends Shape {
    double radius

    Circle(double radius) {
        super('circle')
        this.radius = radius
    }

    double area() { PI * radius * radius }

    static Closure<Circle> unit = { new Circle(1) }
}

interface Drawable {
    String FORMAT = 'svg'
    void draw(Map options)
    default String name() { 'drawable' }
}

trait Named {
    String name
    String greet() { "Hello, $name!" }
}

enum Color {
    RED('#f00'), GREEN('#0f0') {
        @Override String pretty() { 'green!' }
    },
    BLUE('#00f');

    final String hex

    Color(String hex) { this.hex = hex }

    String pretty() { name().toLowerCase() }
}

@interface Tagged {
    String value() default ''
    int weight() default 1
}

@Field int counter = 0

def helper(x, y = 2) {
    def text = $/ dollar slashy with } and ' and " /$
    x + y
}

String render(Shape s) {
    '''triple { single
    ''' + s.describe()
}

println render(new Circle(2))
