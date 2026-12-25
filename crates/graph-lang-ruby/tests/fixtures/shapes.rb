# frozen_string_literal: true

require "json"

=begin
A block comment: def nope; end
=end

module Shapes
  VERSION = "1.0"
  UNITS = %w[cm in].freeze

  class Shape
    attr_reader :name, :sides
    attr_accessor :color

    def initialize(name, sides = 0)
      @name = name
      @sides = sides
      @color = :red if sides > 2
      raise ArgumentError, "bad" unless name
    end

    def area = 0

    def to_s
      "#{name} (#{sides} sides, #{@color.to_s.then { |c| "color: #{c}" }})"
    end

    def ==(other)
      other.is_a?(Shape) && other.name == name
    end

    def valid?
      return false if sides.negative?
      name.match?(/\A[a-z]+\z/i)
    end

    alias eql? ==
    alias_method :label, :to_s

    class << self
      def build(name)
        new(name)
      end
    end

    def self.registry
      @registry ||= {}
    end
  end

  class Circle < Shape
    def initialize(radius)
      super("circle")
      @radius = radius
    end

    def area
      Math::PI * @radius**2
    end

    def describe
      <<~TEXT.strip
        A circle; it does not end here
        end
      TEXT
    end
  end

  Point = Struct.new(:x, :y) do
    def distance
      Math.sqrt(x**2 + y**2)
    end
  end

  def Circle.unit
    new(1)
  end
end

def helper(list)
  list.each do |item|
    puts item
  end
  while list.any? do list.pop end
end
