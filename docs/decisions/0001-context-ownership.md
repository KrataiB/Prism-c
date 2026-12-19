# Context ownership and module boundaries

Status: accepted for library 0.2.0, 2026-12-19.

## Context

The original public session structure embedded its media key schedule. Applications
also allocated receiver, cookie, limiter and cache implementation structures. A
media-only opaque conversion would leave session callers dependent on those
private layouts. The wire format does not require exposing any of this storage.

## Decision

Use factories and null-safe destructors for receivers, sessions and shared
responder admission contexts. Copy constructor values and credential bytes;
borrow callback user pointers. Keep provisioning keypairs as explicit values so
the separate POSIX adapter can persist them without accessing session internals.

A session owns its media context at a stable address. Rekey replaces its internal
contents. Close zeroizes it and makes subsequent operations return a state error.
The pointer expires at session destruction; borrowers never free it. Public
metadata includes the session identifier and epoch, never raw key bytes.

The admission context groups the existing cookie, rate-limit and response-cache
implementations. Responders share it on one application-owned thread. No hidden
thread or network operation is introduced. The default bounded limits follow the
examples in specification section 8.6. Admission contexts outlive their responder
sessions. A cached response is bound to the session that installed its matching
state. Duplicate requests must be routed to that session; a different session
returns a state error. Closing or destroying the owner, or expiring pending rekey
state, invalidates its cached responses.

The provider, Noise and key-schedule interfaces are private. Applications include
only installed headers. Narrow private includes remain available to module unit
tests and the deterministic, synthetic interoperability helper.

## Consequences

This is a deliberate source/ABI break requiring recompilation and the migration
steps in ../migration.md. Existing wire bytes and identity storage remain
unchanged. Construction allocates state; steady-state receiver ingestion does
not allocate. Separate core and POSIX libraries keep OS operations out of the
protocol implementation.

The caller owns destruction order and synchronization. Using a borrowed handle
after destroying its session remains invalid C memory access; close-time errors
do not make dangling pointers safe.
