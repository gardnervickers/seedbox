<<<<<<< HEAD
%% BEAM probes for the PV translator, run by the x86-64 and AArch64 BEAM
%% JIT: reduction-counted preemption among processes that never block,
%% message passing (copying, selective receive, monitors), per-process heaps
%% with their own collections, hibernation, off-heap binaries and ETS; and
%% hot code loading with processes left in old code, where each load makes
%% the previous version old code so the JIT writes new machine code while
%% processes still run the old.
||||||| 5b21c59f6
%% BEAM probes for the PV translator, ported from the retired DynamoRIO language
%% corpus and run by the x86-64 and AArch64 BEAM JIT: reduction-counted
%% preemption among processes that never block, message passing (copying,
%% selective receive, monitors), per-process heaps with their own collections,
%% hibernation, off-heap binaries and ETS; and hot code loading with processes
%% left in old code, where each load makes the previous version old code so the
%% JIT writes new machine code while processes still run the old.
=======
%% BEAM probes for the PV translator, run by the x86-64 and AArch64 BEAM JIT: reduction-counted
%% preemption among processes that never block, message passing (copying,
%% selective receive, monitors), per-process heaps with their own collections,
%% hibernation, off-heap binaries and ETS; and hot code loading with processes
%% left in old code, where each load makes the previous version old code so the
%% JIT writes new machine code while processes still run the old.
>>>>>>> origin/fix/drop-test-headers
%%
%% There is no untranslated control run on the application path, so the image
%% judges itself. The driver (no scenario) runs every scenario in its own
%% emulator, with the flags that scenario needs, and compares each emitted value
%% with the expected value or activity floor in scenarios/0. Every concurrent
%% result is recomputed by one process, so no expected value depends on
%% scheduling, and the floors (reductions consumed, collections completed, heap
%% words reclaimed, a module purged and reloaded with old and new code observed)
%% fail a run that silently stopped exercising the emulator.
-module(erlruntime).
-export([main/0, main/1, summer/1, hold/1, spinner/6, relay/1]).

%% One fixed seed keeps every expected value a property of this source.
-define(SEED, 1588635010).

%% Where the Dockerfile puts the two prebuilt versions of fzhot.
-define(HOT_DIR, "/app/hot").

%% ---------------------------------------------------------------------------
%% emitting and checking

emit(Key, Value) -> io:format("~s ~p~n", [Key, Value]).

fail(Msg) ->
    io:format("FAIL ~s~n", [Msg]),
    halt(1).

check(What, Got, Want) ->
    Got =:= Want orelse fail(io_lib:format("~s: ~p, want ~p", [What, Got, Want])).

%% Counters for what the scenario observed, kept in the process dictionary so
%% an emitted count is a measurement and never a restatement of a loop bound.
bump(Key) -> put(Key, counter(Key) + 1).
counter(Key) -> case get(Key) of undefined -> 0; N -> N end.

%% What the emulator itself did, emitted by every scenario. Reductions and
%% collections are counted for the whole node since it started, so they are
%% floors: which processes run and collect is fixed by the program, but the
%% exact totals move with the emulator build.
activity() ->
    {Reductions, _} = erlang:statistics(reductions),
    {Gcs, Reclaimed, 0} = erlang:statistics(garbage_collection),
    emit("flavor", erlang:system_info(emu_flavor)),
    emit("reductions", Reductions),
    emit("gcs", Gcs),
    emit("reclaimed", Reclaimed).

%% ---------------------------------------------------------------------------
%% reductions

%% CPU-bound work: tail calls and arithmetic only, so only reduction counting
%% preempts it.
work(N) -> work(N, 16#9E3779B9, 0).
work(0, X, Acc) -> Acc bxor X;
work(N, X, Acc) ->
    X1 = (X * 1103515245 + 12345) band 16#ffffffff,
    work(N - 1, X1, (Acc + (X1 bsr 7)) band 16#fffffffffff).

fib(N) when N < 2 -> N;
fib(N) -> fib(N - 1) + fib(N - 2).

%% Each process spins on an atomic until the token is its own. This scenario
%% runs with one scheduler, so every hand-off needs the spinner holding it to
%% run out of reductions.
spin_ring(N, Rounds) ->
    Ref = atomics:new(1, []),
    Self = self(),
    Pids = [spawn(?MODULE, spinner, [Ref, I, N, Rounds, 0, Self]) || I <- lists:seq(0, N - 1)],
    [receive {P, Acc} -> Acc end || P <- Pids].

spinner(_Ref, _I, _N, 0, Acc, Parent) ->
    Parent ! {self(), Acc};
spinner(Ref, I, N, Rounds, Acc, Parent) ->
    case atomics:get(Ref, 1) rem N of
        I ->
            Acc1 = work(500 + I * 10) bxor Acc,
            atomics:add(Ref, 1, 1),
            spinner(Ref, I, N, Rounds - 1, Acc1, Parent);
        _ ->
            spinner(Ref, I, N, Rounds, Acc, Parent)
    end.

%% The same accumulators, computed by one process in one pass.
spin_want(N, Rounds) ->
    [lists:foldl(fun(_, Acc) -> work(500 + I * 10) bxor Acc end, 0, lists:seq(1, Rounds))
     || I <- lists:seq(0, N - 1)].

ring(M, Laps) ->
    Self = self(),
    First = lists:foldl(fun(_, Next) -> spawn(?MODULE, relay, [Next]) end, Self,
                        lists:seq(1, M - 1)),
    First ! {token, 0, M * Laps},
    receive_ring(First).

receive_ring(First) ->
    receive
        {token, V, 0} -> stop_ring(First), V;
        {token, V, K} ->
            First ! {token, (V * 31 + K) band 16#ffffffff, K - 1},
            receive_ring(First)
    end.

relay(Next) ->
    receive
        stop -> Next ! stop;
        {token, V, 0} -> Next ! {token, V, 0}, relay(Next);
        {token, V, K} -> Next ! {token, (V * 31 + K) band 16#ffffffff, K - 1}, relay(Next)
    end.

stop_ring(First) ->
    First ! stop,
    receive stop -> ok end.

ring_want(Total) -> ring_want(0, Total).
ring_want(V, 0) -> V;
ring_want(V, K) -> ring_want((V * 31 + K) band 16#ffffffff, K - 1).

reductions() ->
    rand:seed(exsss, {?SEED, 17, 31}),
    Works = [rand:uniform(50000) + 10000 || _ <- lists:seq(1, 40)],
    Self = self(),
    Pids = [spawn(fun() -> Self ! {self(), work(W)} end) || W <- Works],
    Results = [receive {P, R} -> R end || P <- Pids],
    check("workers", Results, [work(W) || W <- Works]),
    emit("workers", erlang:phash2(Results)),

    Spin = spin_ring(4, 50),
    check("spin_ring", Spin, spin_want(4, 50)),
    emit("spin_ring", erlang:phash2(Spin)),

    Ring = ring(40, 40),
    check("ring", Ring, ring_want(40 * 40)),
    emit("ring", Ring),

    %% Results reported as exit reasons through monitors, in completion order,
    %% then sorted.
    Mons = [spawn_monitor(fun() -> exit({fib, K, fib(K)}) end) || K <- lists:seq(10, 20)],
    Downs = lists:sort([receive {'DOWN', MRef, process, Pid, Reason} -> Reason end
                        || {Pid, MRef} <- Mons]),
    check("monitors", Downs, [{fib, K, fib(K)} || K <- lists:seq(10, 20)]),
    emit("monitors", erlang:phash2(Downs)),

    %% Selective receive from a mailbox filled in reverse order.
    Count = 500,
    [self() ! {msg, I, I * I} || I <- lists:seq(Count, 1, -1)],
    InOrder = [receive {msg, I, V} -> V end || I <- lists:seq(1, Count)],
    check("selective", InOrder, [I * I || I <- lists:seq(1, Count)]),
    emit("selective", erlang:phash2(InOrder)),

    %% Exceptions raised and caught in JIT code.
    Errs = [catch_kind(I) || I <- lists:seq(1, 1000)],
    emit("exceptions", erlang:phash2(lists:sort(maps:to_list(lists:foldl(
        fun(K, M) -> maps:update_with(K, fun(C) -> C + 1 end, 1, M) end, #{}, Errs))))),
    activity().

catch_kind(I) ->
    try
        case I rem 5 of
            0 -> 1 div (I rem 1);
            1 -> {ok, _} = list_to_tuple([error, I]);
            2 -> element(I, {a});
            3 -> binary_to_integer(<<"x", (integer_to_binary(I))/binary>>);
            4 -> I
        end
    of
        V -> {value, V rem 3}
    catch
        error:badarith -> badarith;
        error:{badmatch, _} -> badmatch;
        error:badarg -> badarg
    end.

%% ---------------------------------------------------------------------------
%% heap

%% Builds and keeps a growing structure, so the process heap grows and is
%% collected many times. Reports what its own heap did alongside the digest.
grower(Seed, N, Parent) ->
    rand:seed(exsss, {Seed, 3, 5}),
    Digest = summarize(grow(N, [], #{}, <<>>)),
    {total_heap_size, Heap} = process_info(self(), total_heap_size),
    Parent ! {self(), {Digest, Heap}}.

grow(0, L, M, B) -> {L, M, B};
grow(N, L, M, B) ->
    R = rand:uniform(1 bsl 30),
    L1 = case R rem 2000 of 0 -> []; _ -> [{R, integer_to_list(R)} | L] end,
    M1 = maps:put(R rem 4096, {R, L1 =:= []}, M),
    B1 = case R rem 5000 of 0 -> <<>>; _ -> <<B/binary, (R band 255)>> end,
    _ = case R rem 1000 of 0 -> erlang:garbage_collect(); _ -> ok end,
    grow(N - 1, L1, M1, B1).

summarize({L, M, B}) ->
    erlang:phash2({L, lists:sort(maps:to_list(M)), B}).

grow_want(Seed, N) ->
    rand:seed(exsss, {Seed, 3, 5}),
    summarize(grow(N, [], #{}, <<>>)).

%% A process that sums large messages: every send copies the list into its heap.
summer(Parent) ->
    receive
        {sum, L, Bin} ->
            Parent ! {summed, lists:sum(L), byte_size(Bin), binary:last(Bin)},
            summer(Parent);
        hibernate ->
            erlang:hibernate(?MODULE, summer, [Parent]);
        stop ->
            ok
    end.

hold(L) ->
    receive
        {sum, From} -> From ! {held, self(), lists:sum(L)}, hold(L)
    end.

heap() ->
    Self = self(),
    Seeds = [?SEED + I || I <- lists:seq(1, 8)],
    N = 4000,
    Opts = fun(I) -> [{min_heap_size, 233 * (1 + I rem 4)},
                      {fullsweep_after, element(1 + I rem 3, {0, 5, 65535})}] end,
    Pids = [{S, spawn_opt(fun() -> grower(S, N, Self) end, Opts(S))} || S <- Seeds],
    Got = [receive {P, R} -> R end || {_, P} <- Pids],
    check("growers", [D || {D, _} <- Got], [grow_want(S, N) || S <- Seeds]),
    emit("growers", erlang:phash2([D || {D, _} <- Got])),
    emit("grower_heap", lists:max([H || {_, H} <- Got])),

    %% Collections of other processes while they hold large heaps.
    Holders = [spawn(?MODULE, hold, [lists:seq(1, 20000 + I)]) || I <- lists:seq(1, 8)],
    [true = erlang:garbage_collect(P) || P <- Holders, _ <- [1, 2]],
    HeldSums = [begin P ! {sum, self()}, receive {held, P, V} -> V end end || P <- Holders],
    check("holders", HeldSums, [lists:sum(lists:seq(1, 20000 + I)) || I <- lists:seq(1, 8)]),
    emit("holders", erlang:phash2(HeldSums)),

    %% Large copied messages and shared off-heap binaries.
    S = spawn(fun() -> summer(Self) end),
    Sums = [begin
                L = lists:seq(1, 10000 + K * 37),
                Bin = binary:copy(<<K:8>>, 100 + K * 1000),
                S ! {sum, L, Bin},
                receive {summed, V, Sz, Last} -> {V, Sz, Last} end
            end || K <- lists:seq(1, 20)],
    check("messages", Sums,
          [{lists:sum(lists:seq(1, 10000 + K * 37)), 100 + K * 1000, K band 255}
           || K <- lists:seq(1, 20)]),
    emit("messages", erlang:phash2(Sums)),
    S ! stop,

    %% Hibernation compacts the heap; the process wakes on the next message.
    H = spawn(fun() -> summer(Self) end),
    Wakes = [begin
                 H ! hibernate,
                 H ! {sum, lists:seq(1, K * 100), <<K>>},
                 receive {summed, V, _, _} -> V end
             end || K <- lists:seq(1, 50)],
    check("hibernate", Wakes, [lists:sum(lists:seq(1, K * 100)) || K <- lists:seq(1, 50)]),
    emit("hibernate", erlang:phash2(Wakes)),

    %% ETS: off-heap terms copied in and out.
    T = ets:new(t, [ordered_set, public]),
    rand:seed(exsss, {?SEED, 7, 9}),
    [ets:insert(T, {rand:uniform(100000), I, lists:duplicate(I rem 20, I)})
     || I <- lists:seq(1, 8000)],
    [ets:delete(T, K) || K <- lists:seq(1, 100000, 3)],
    Sel = ets:select(T, [{{'$1', '$2', '_'}, [{'<', '$1', 5000}], [{{'$1', '$2'}}]}]),
    emit("ets", erlang:phash2({ets:info(T, size), Sel, ets:first(T), ets:last(T)})),
    ets:delete(T),
    activity().

%% ---------------------------------------------------------------------------
%% hotCode

%% Two prebuilt versions of fzhot, loaded alternately: each load makes the
%% previous version old code (and frees the version before it, purged first), so
%% the JIT writes new code while processes still run the old. A server process
%% stays in old code behind a message barrier; new external calls must use the
%% new version; soft_purge must refuse while the old code runs and succeed once
%% the server moved on (an external call) or exited; a hard purge kills a process
%% left in old code.

hot_load(V) ->
    Path = filename:join([?HOT_DIR, "v" ++ integer_to_list(V), "fzhot.beam"]),
    {ok, Bin} = file:read_file(Path),
    case code:load_binary(fzhot, Path, Bin) of
        {module, fzhot} -> bump(loads), ok;
        Other -> fail(io_lib:format("load v~p: ~p", [V, Other]))
    end.

hot_k(1) -> 16#9e3779b9;
hot_k(2) -> 16#5bd1e995.

hot_model(_V, X, 0) -> X;
hot_model(V, X, N) -> hot_model(V, ((X bxor hot_k(V)) * 31 + N) band 16#ffffffffff, N - 1).

hot_ping(P, X) ->
    P ! {ping, self(), X},
    receive {pong, P, V, R} -> {V, R} end.

hot_code() ->
    rand:seed(exsss, {?SEED, 11, 13}),
    hot_load(1),
    Cycles = 8,
    Log = [hot_cycle(K) || K <- lists:seq(1, Cycles)],
    emit("cycles", Cycles),
    emit("log", erlang:phash2(Log)),
    emit("final", fzhot:version()),
    %% What the cycles actually observed: the first load plus one per cycle, old
    %% code present after each of those, two soft purges refused per cycle while
    %% a process still ran the old code, the soft purges that then succeeded,
    %% and the hard purges that killed the bystander outright.
    emit("loads", counter(loads)),
    emit("old_code_seen", counter(old_code)),
    emit("soft_refusals", counter(soft_refusals)),
    emit("soft_purges", counter(soft_purges)),
    emit("hard_kills", counter(hard_kills)),
    code:purge(fzhot),
    true = code:delete(fzhot),
    code:purge(fzhot),
    emit("unloaded", code:is_loaded(fzhot)),
    activity().

hot_cycle(K) ->
    Self = self(),
    A = fzhot:version(),
    B = 3 - A,
    X = rand:uniform(1 bsl 40),
    check("external A", fzhot:compute(X, 300), hot_model(A, X, 300)),
    %% A server and a bystander, both in version A.
    P = spawn(fun() -> fzhot:start(Self) end),
    receive {started, P, A} -> ok end,
    Q = spawn(fun() -> fzhot:start(Self) end),
    receive {started, Q, A} -> ok end,
    QRef = monitor(process, Q),
    check("ping A", hot_ping(P, X), {A, hot_model(A, X, 200)}),
    %% Version A becomes old code: version B is loaded (A's predecessor was
    %% purged last cycle).
    check("purged before load", erlang:check_old_code(fzhot), false),
    hot_load(B),
    check("old code present", erlang:check_old_code(fzhot), true),
    bump(old_code),
    check("external B", {fzhot:version(), fzhot:compute(X, 300)}, {B, hot_model(B, X, 300)}),
    %% The server still runs A behind its receive.
    check("ping old", hot_ping(P, X + 1), {A, hot_model(A, X + 1, 200)}),
    check("soft purge refused", code:soft_purge(fzhot), false),
    bump(soft_refusals),
    check("in old code", erlang:check_process_code(P, fzhot), true),
    %% Move the server on: an external call (even cycles) or an exit (odd ones).
    Mode = K rem 2,
    case Mode of
        0 ->
            P ! {upgrade, Self},
            receive {upgraded, P} -> ok end,
            check("ping new", hot_ping(P, X + 2), {B, hot_model(B, X + 2, 200)}),
            check("moved to new code", erlang:check_process_code(P, fzhot), false);
        1 ->
            P ! {exit, Self},
            receive {bye, P, A} -> ok end
    end,
    %% The bystander keeps the old code alive: soft purge still refuses, a hard
    %% purge kills it.
    check("soft purge with bystander", code:soft_purge(fzhot), false),
    bump(soft_refusals),
    Purged = case K rem 3 of
                 0 ->
                     code:purge(fzhot),
                     bump(hard_kills),
                     receive {'DOWN', QRef, process, Q, Reason} -> Reason end;
                 _ ->
                     Q ! {upgrade, Self},
                     receive {upgraded, Q} -> ok end,
                     check("soft purge", code:soft_purge(fzhot), true),
                     bump(soft_purges),
                     Q ! {exit, Self},
                     receive {bye, Q, B} -> ok end,
                     receive {'DOWN', QRef, process, Q, normal} -> soft end
             end,
    check("no old code", erlang:check_old_code(fzhot), false),
    case Mode of
        0 -> P ! {exit, Self}, receive {bye, P, B} -> ok end;
        1 -> ok
    end,
    {K, A, B, Mode, Purged}.

%% ---------------------------------------------------------------------------
%% scenarios

%% Each check is one {key, expectation} pair. `{min, N}` is an activity floor,
%% used only where the count is a property of the emulator build rather than of
%% the program; everything else is exact.
scenarios() ->
    [{"reductions",
      %% One scheduler, so a spinner that never blocks can only lose the
      %% processor by running out of reductions.
      ["+S", "1"],
      [{"flavor", "jit"},
       {"workers", "34670023"},
       {"spin_ring", "10493030"},
       {"ring", "3882826976"},
       {"monitors", "127630260"},
       {"selective", "130997503"},
       {"exceptions", "13081560"},
       %% Reductions consumed and collections completed, node wide. Which
       %% processes run and collect is fixed by the program, but how many
       %% reductions a call costs is the emulator's own accounting: arm64 spent
       %% 6.7 million here and x86-64 9.2 million.
       {"reductions", {min, 4000000}},
       {"gcs", {min, 800}}]},
     {"heap", [],
      [{"flavor", "jit"},
       {"growers", "1235586"},
       {"holders", "60229030"},
       {"messages", "86904634"},
       {"hibernate", "71040815"},
       {"ets", "5415750"},
       %% The largest grower heap reached 393300 words on both architectures;
       %% how large a heap the emulator grows for a given live set is its own
       %% sizing policy, so this is a floor.
       {"grower_heap", {min, 200000}},
       {"reductions", {min, 2000000}},
       {"gcs", {min, 500}},
       {"reclaimed", {min, 4000000}}]},
     {"hotCode", [],
      [{"flavor", "jit"},
       {"cycles", "8"},
       {"log", "18341661"},
       {"final", "1"},
       {"loads", "9"},
       {"old_code_seen", "8"},
       {"soft_refusals", "16"},
       {"soft_purges", "6"},
       {"hard_kills", "2"},
       {"unloaded", "false"},
       {"gcs", {min, 100}}]}].

%% ---------------------------------------------------------------------------
%% driver

%% judge compares one scenario's emitted lines with its checks. An absent key is
%% a failure, never a pass.
judge(Name, Checks, Output) ->
    Lines = [L || L <- string:split(Output, "\n", all), L =/= ""],
    Emitted = maps:from_list(
        [{Key, Value} || L <- Lines,
                         [Key, Value] <- [string:split(L, " ")]]),
    [io:format("erl.~s ~s~n", [Name, L]) || L <- Lines],
    lists:flatmap(fun({Key, Want}) -> verdict(Key, Want, maps:find(Key, Emitted)) end, Checks).

verdict(Key, _Want, error) ->
    [io_lib:format("~s absent", [Key])];
verdict(Key, {min, Min}, {ok, Got}) ->
    case string:to_integer(Got) of
        {N, ""} when N >= Min -> [];
        _ -> [io_lib:format("~s = ~s, want at least ~p", [Key, Got, Min])]
    end;
verdict(_Key, Want, {ok, Want}) ->
    [];
verdict(Key, Want, {ok, Got}) ->
    [io_lib:format("~s = ~s, want ~s", [Key, Got, Want])].

%% Each scenario runs in its own emulator, so hot code loading and the
%% one-scheduler setting cannot reach the others.
run(Name, Flags) ->
    Errors = "/tmp/erlruntime-" ++ Name ++ ".err",
    Command = lists:join(" ", ["erl", "-noshell", "-noinput", "-pa", "/app"] ++ Flags ++
                              ["-run", "erlruntime", "main", Name, "2>", Errors]),
    Port = open_port({spawn_executable, "/bin/sh"},
                     [{args, ["-c", lists:flatten(Command)]},
                      exit_status, binary, use_stdio, stream]),
    {Output, Status} = collect(Port, []),
    Stderr = case file:read_file(Errors) of
                 {ok, Bytes} -> string:trim(unicode:characters_to_list(Bytes));
                 _ -> ""
             end,
    {Output, Status, Stderr}.

collect(Port, Acc) ->
    receive
        {Port, {data, Data}} -> collect(Port, [Data | Acc]);
        {Port, {exit_status, Status}} ->
            {unicode:characters_to_list(lists:reverse(Acc)), Status}
    end.

drive() ->
    Outcomes = [begin
                    {Output, Status, Stderr} = run(Name, Flags),
                    Bad = judge(Name, Checks, Output) ++
                        case Status of
                            0 -> [];
                            _ -> [io_lib:format("child: status ~p, ~s", [Status, Stderr])]
                        end,
                    case Bad of
                        [] ->
                            io:format("SCENARIO erl.~s: PASS (~p checks)~n",
                                      [Name, length(Checks)]),
                            {pass, length(Checks)};
                        _ ->
                            io:format("SCENARIO erl.~s: FAIL ~s~n",
                                      [Name, lists:join("; ", Bad)]),
                            {Name, length(Checks)}
                    end
                end || {Name, Flags, Checks} <- scenarios()],
    Total = lists:sum([N || {_, N} <- Outcomes]),
    Passed = length([x || {pass, _} <- Outcomes]),
    Failed = [Name || {Name, _} <- Outcomes, Name =/= pass],
    case Failed of
        [] ->
            io:format("RESULT pass erlruntime: ~p of ~p scenarios, ~p checks~n",
                      [Passed, length(Outcomes), Total]),
            halt(0);
        _ ->
            io:format("RESULT fail erlruntime: ~p of ~p scenarios, ~p checks, failed ~s~n",
                      [Passed, length(Outcomes), Total, lists:join(",", Failed)]),
            halt(1)
    end.

%% `erl -run erlruntime main` with no scenario drives; with one it is the child.
main() ->
    drive().

main([Scenario]) ->
    try
        case Scenario of
            "reductions" -> reductions();
            "heap" -> heap();
            "hotCode" -> hot_code();
            _ -> fail("unknown scenario " ++ Scenario)
        end,
        halt(0)
    catch
        C:E:St -> fail(io_lib:format("~p:~p ~p", [C, E, St]))
    end;
main(_) ->
    fail("usage: erlruntime [reductions|heap|hotCode]").
