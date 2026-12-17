% taskr's planner (design §15), after clingo-dragging's studio schedule.
%
% Time is half-day slots on working days, 0 = this morning (or the next working day's).
% Input facts, written by problem.rs:
%   horizon(N)        slots 0..N-1 can be used
%   capacity(C)       at most C tasks in any slot
%   task(T)           a task to place; T is an index
%   dur(T,D)          its estimate, in slots (D >= 1)
%   weight(T,W)       priority weight: 1 = no priority, higher = more important
%   rank(T,R)         tie-break: older tasks have a higher R
%   deadline(T,L)     it should end by slot boundary L (may be <= 0: already past)
%   pinned(T,P)       it must start at slot P
%   prev(T,P)         it started at slot P in the previous plan
%   dep(A,B)          A depends on B: B must end before A starts
#defined deadline/2.
#defined pinned/2.
#defined prev/2.
#defined dep/2.

slot(0..N-1) :- horizon(N).

% A task is planned if it fits in the horizon (a task that doesn't fit stays unplanned, heavily
% penalized below, rather than making the problem unsatisfiable). Its start is in the order
% encoding: from(T,S) means "T starts at slot S or later", so from(T,0) holds for every planned
% task and from(T,S) implies from(T,S-1). Sums over these atoms make every objective below a
% plain weighted count, which the solver bounds far better than sums of start*weight products.
{ planned(T) } :- task(T), dur(T,D), horizon(N), D <= N.
from(T,0) :- planned(T).
{ from(T,S) } :- planned(T), dur(T,D), horizon(N), S = 1..N-D.
:- from(T,S), S > 0, not from(T,S-1).
start(T,S) :- from(T,S), not from(T,S+1).

% Pins are hard. They hold under the assumption use_pin(T), so that when pins can't all be met
% the solver's unsatisfiable core names the pins in conflict.
{ use_pin(T) } :- pinned(T,_).
:- use_pin(T), not planned(T).
:- use_pin(T), pinned(T,P), not from(T,P).
:- use_pin(T), pinned(T,P), from(T,P+1).

% Dependencies are hard: a dependent is only planned if what it waits for is, and starts after
% it ends (B starting at S or later means A starts at S+D or later). The model refuses cycles;
% one here would leave the tasks on it unplanned.
:- dep(A,B), planned(A), not planned(B).
:- dep(A,B), planned(A), dur(B,D), from(B,S), not from(A,S+D).
reaches(A,B) :- dep(A,B).
reaches(A,C) :- reaches(A,B), dep(B,C).
:- reaches(T,T).

% Capacity is hard: at most C tasks busy in any slot. T is busy in B if it starts in
% B-D+1..B.
busy(T,B) :- slot(B), dur(T,D), B-D+1 > 0, from(T,B-D+1), not from(T,B+1).
busy(T,B) :- slot(B), dur(T,D), B-D+1 <= 0, planned(T), not from(T,B+1).
:- slot(B), capacity(C), C+1 { busy(T,B) : task(T) }.

% Objectives, most important first. Each counts slots; costs are recomputed in Rust (plan.rs),
% so constant offsets are left out.
% @4  plan every task that fits, more important tasks first.
#minimize { W@4,T : task(T), weight(T,W), not planned(T) }.
% @3  priority-weighted lateness: each slot the task ends after its deadline. Deadlines are soft.
#minimize { W@3,T,S : from(T,S), S > 0, deadline(T,L), dur(T,D), S > L-D, weight(T,W) }.
% @2  stability: each slot moved from the previous plan.
#minimize { 1@2,T,S : prev(T,P), from(T,S), S > 0, S > P }.
#minimize { 1@2,T,S : prev(T,P), planned(T), slot(S), S > 0, S <= P, not from(T,S) }.
% @1  start early, more important tasks first.
#minimize { W@1,T,S : from(T,S), S > 0, weight(T,W) }.
% @0  then older tasks first.
#minimize { R@0,T,S : from(T,S), S > 0, rank(T,R) }.

% Search: try early starts first (with --heuristic=Domain), so good plans come early.
#heuristic from(T,S) : planned(T), slot(S), S > 0. [1,false]
#heuristic planned(T) : task(T). [1,true]

#show start/2.
