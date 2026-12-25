## Shapes: a fixture with every declaration the extractor reports.
#[ A block comment #[ nested ]# with "quotes" and `ticks` ]#
import std/[math, strformat, tables]
from strutils import `%`, join

{.push raises: [].}

type
  Color* {.pure.} = enum ## Doc comment
    red = "r", green
    blue = (5, "b,c")

  Unit = float
  Meters* = distinct float

  Point*[T] = object
    x*, y*: T
    when defined(debug):
      tag: string

  Shape* = ref object of RootObj
    name: string           # it's "fine"
    `type`*: int
    case kind*: ShapeKind
    of skCircle: radius: float
    of skRect:
      w, h: float
    else: discard

  ShapeKind = enum skCircle, skRect, skNone

  Pair = tuple[first: int, second, third: string]
  Triple = tuple
    a: int
    b: seq[(int, string)]

  Drawable = concept x
    x.draw() is string
    proc area(x: Self): float

  Callback* = proc (s: Shape): bool {.nimcall.}

const
  maxSides* = 0xFF'u8
  usage = """
Usage: shapes "file"
  proc notAProc() = discard
"""

let origin = Point[int](x: 0, y: 0)
var
  counter {.threadvar.}: int
  a, b: int

proc area*(s: Shape): float

proc newShape*(T: typedesc[Shape], name: string): Shape =
  proc helper(x: int): int = x
  let local = helper(1)
  result = Shape(name: name)

func `+`*[T](a, b: Point[T]): Point[T] =
  Point[T](x: a.x + b.x, y: a.y + b.y)

proc `name=`*(
  s: var Shape,
  value: string
) {.inline.} =
  s.name = value

method draw*(s: Shape): string {.base.} = fmt"{s.name}\"

method draw*(s: Other): string = "o"

iterator items*(p: Point[int]): int =
  for i in 0..<p.x: yield i

converter toFloat(m: Meters): float = float(m)

template withShape*(s: Shape, body: untyped) =
  block:
    let it {.inject.} = s
    body

macro dump(n: varargs[untyped]): untyped =
  quote do:
    proc `n`() = discard

when defined(windows):
  const sep* = '\\'
  proc open(path: string): int = 1
elif defined(posix): const sep* = '/'
else:
  const sep* = '"'
  type Handle = int

block:
  type Hidden = object
  let hidden = 1
  proc check(x: Hidden) = discard

task docs, "Builds the docs":
  exec "nim doc shapes.nim"

when isMainModule:
  let shape = newShape(Shape, "a")
  echo shape.name, 1'u8, re"\d""x"
