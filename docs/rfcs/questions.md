# Questions waiting for an answer

Written on 22 December 2026. Each has a recommendation, so "yes" is enough, for example
"1 to 4 yes, 5 no". Remove a question here when it is answered and record the answer in
its RFC. The numbers do not change when others are removed.

## UDP

Wisps issue 16. There is no RFC, the change is small.

57. **Shall a UDP socket be able to hand over many packets at once?** Today each packet costs one
    call to the system, also when a thousand are waiting. The proposal is
    `for packet in socket.receive(upTo: 64)? { … }`, which returns the packets that are there and
    waits only if there is none. Linux has a call for that, `recvmmsg`. On macOS it is a loop, so
    there only the code gets shorter. `receive()` stays.
    *Recommended: yes, and keep it only if the quiet speed round shows a gain on Linux.*

The next free number is 58.
