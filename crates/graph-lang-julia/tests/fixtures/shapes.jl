#= Shapes: a fixture with every declaration #= the extractor =# reports. =#
module Shapes

using LinearAlgebra: norm
import Base: show, +, -

export Circle, area,
       scale!

"The most \"sides\" of a shape: $(join(["a", "b"], ")"))."
const MAX_SIDES = 0x10
const ORIGIN, UNIT = (0.0, 0.0),
    1.5e-3
const TABLE = let cache = Dict{Symbol,Int}()
    lookup(k) = get(cache, k, 0)
    lookup
end

"""
    AbstractShape

An example: `end` and 'quotes'.
"""
abstract type AbstractShape{T<:Real} end
primitive type Handle <: Unsigned 32 end

@enum Color::UInt8 red green = 2 blue
@enum Kind begin
    solid = 1
    dashed
end

struct Circle{T} <: AbstractShape{T}
    "The radius."
    radius::T
    name
    Circle{T}(r) where {T} = new{T}(r, "c")
    function Circle(r::T) where T
        r < 0 && error("bad")
        return new{T}(r, "c")
    end
end

Base.@kwdef mutable struct Options
    const width::Int = 1
    tags::Vector{String} = ["a", "end"]
end

struct Empty end

@doc raw"The area, \pi r^2." area(c::Circle) = π * c.radius^2

function area(s::AbstractShape)::Float64
    helper(x) = x[end]
    total = sum(x -> x^2, [p for p in s.points if p > 0])
    for i in 1:3
        total += s.points[begin + i:end]' * 2
    end
    return if total > 0 total else 0.0 end
end

@inline function scale!(c, k::Real)
    c.radius *= k
    c
end

function render end

Base.:+(a::Circle, b::Circle) = Circle(a.radius + b.radius)
Base.show(io::IO, c::Circle) = print(io, "Circle(", c.radius, ')')
function Base.:(==)(a::Circle, b::Circle)
    a.radius == b.radius
end
(c::Circle)(x) = x * c.radius
∇f(x)::Float64 = x' * x

macro shape(name, ex)
    quote
        function $(esc(name))(x) $ex end
    end
end

@static if VERSION >= v"1.6"
    compat(x) = :new
else
    compat(x) = :(old($x))
end

for T in (:Square, :Rect)
    @eval $T(x) = Circle(x)
end

baremodule Inner
    f(x) = x
end

end # module

y = map([1, 2]) do x
    local_fn(z) = z
    x
end
