#!/usr/bin/env ocaml
(* Shapes. "a *) string", '"' and (* nested *) {x| *) |x} don't *)
#use "topfind";;
open Printf
include Foo.Bar

let max_sides = 0xFF
let pi : float = 3.14e+0
let name' = "a\"(*" and quote = '"'
let () = print_endline "start"
let _ = ignore max_sides
let raw = {id|let x = 1 |} (* |id}
let area r = pi *. r ** 2.
let rec even n = if n = 0 then true else odd (n - 1)
and odd n = let m = n - 1 in match n with 0 -> false | _ -> even m
let square : int -> int = fun x -> x * x
let classify = function
  | 0 -> `Zero
  | n when n < 0 -> (let neg = 'a' in ignore neg; `Neg)
  | _ -> begin let p = "x" in ignore p; `Pos end
let ( +. ) a b = a + b
let ( let* ) x f = f x
let (mod) a b = a - b
let width, (height, _) = (1, (2, 3))
let[@inline] tagged (type a) (x : a) = (x [@warning "-8"])
let local = let module M = struct let hidden = 1 type t = int end in M.hidden

type color = Red | Green of int * string | Blue of { depth : int; mutable dark : bool }
[@@deriving show, eq]
type 'a tree =
  | Leaf
  | Node of 'a tree * 'a * 'a tree (** doc | not one *)
and ('k, +'v) point = {
  x : 'k; (* the x *)
  mutable y : 'v -> int [@default 1];
  o : < m : int; n : int >;
}
type _ expr = Int : int -> int expr | Pair : 'a expr * 'b expr -> ('a * 'b) expr
type alias = Stdlib.String.t
type tag = [ `A | `B of int ]
type open_ = ..
type open_ += Extra of int
type never = |
exception Bad_shape of string
exception Again = Not_found
external length : string -> int = "caml_length" [@@noalloc]

module type SHAPE = sig
  type t
  val area : t -> float
  val sides : int
  module Sub : sig val z : unit end
end
module Circle : SHAPE with type t = float and module Sub = Sub = struct
  type t = float
  let area r = pi *. r
  let sides = 0
  module Sub = struct let z = () end
end
module Make (S : SHAPE) (_ : sig end) = struct
  include S
  let twice x = 2. *. S.area x
end
module rec Even : sig type t end = struct type t = int end
and Odd : module type of Even = Even
module Colors = Map.Make (struct
  type t = color
  let compare = compare
end)

class virtual ['a] counter (start : int) = let step = 1 in object (self)
  inherit base
  val mutable count = start
  method virtual reset : unit
  method! private incr ?(by = step) () = count <- count + by; let c = self in c#get
  method get = count
  initializer count <- 0
end
and other = object method m = 1 end
class type readable = object method read : string end

let%expect_test "prints it" = print_string "x"; [%expect {| let y = 1 |}]
let%test _ = true
[%%if ocaml_version >= (4, 8, 0)]
let versioned = 1
[%%endif]
[@@@warning "-32"]
let x = 1 in print_int x;;
let last = [| 1.; 'c' |] |> Array.length
