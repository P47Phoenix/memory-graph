%% @doc Shapes. "quoted' in a comment.
-module(shapes).
-behaviour(gen_server).
-behavior('my_proto').
-export([area/1, area/2, start/0, 'odd name'/1]).
-export_type([shape/0]).
-include_lib("kernel/include/logger.hrl").
-compile({inline, [area/1]}).

-define(MAX_SIDES, 16#ff).
-define(SQUARE(X), ((X) * (X))).
-define(OPEN(X), case X of true ->).
-define('Quoted', "a, b. c").
-define(dot, $.).

-record(point, {x = 0 :: integer(), y = 0 :: integer()}).
-record(shape, {
    name :: string() | undefined,   % the name
    'kind',
    draw = fun(A, B) -> C = A, C + B end :: fun((integer(), integer()) -> integer()),
    pick = case ?MAX_SIDES of 3 -> a, b; _ -> c end,
    call = fun lists:map/2,
    bin = <<"a,b", 1:8>>
}).
-record(?MODULE, {state}).

-type shape() :: #shape{} | {circle, float()}.
-type pair(A, B) :: {A, B}.
-opaque handle() :: 0..9.
-type tail() :: nonempty_maybe_improper_list(integer(), any()).

-callback draw(shape(), Opts :: [term()]) -> ok | {error, term()}.
-callback stop() -> fun(() -> ok).

%% Two arities, a guard and a float before a full stop.
-spec area(shape()) -> float().
area({circle, R}) when R > 0.0 ->
    3.14 * ?SQUARE(R);
area(#shape{name = N} = S) ->
    F = fun Loop(0) -> 0; Loop(X) -> Loop(X - 1) end,
    G = fun area/2,
    case N of
        "it's" -> S#shape.name;
        _ when $" =:= $', $\s < $\\ -> F(G);
        _ -> 1.0
    end.

-spec area(shape(), <<_:8, _:_*8>>) -> float().
-doc "Doc. foo() -> bar.".
area(_, <<A, B/binary>>) -> A + size(B) + 1.0.

-ifdef(TEST).
helper(X) -> [X | lists:seq(1, 3)].
-else.
helper(X) -> {X, '.', "."}.
-endif.

'odd name'(X) -> maybe(X, #{a => 1, b := 2}).

maybe(A, _) ->
    try A catch error:_:Stack -> Stack after ok end.

start() ->
    receive stop -> ok after 1000 -> start() end,
    Text = """
      "raw" % no comment
      foo() -> bar.
      """,
    Sigil = ~b"x\"y",
    Raw = ~S(a "b \),
    {Text, Sigil, Raw, node@host, $%, "é" "\"."}.
