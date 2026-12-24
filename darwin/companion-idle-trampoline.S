// ARM64 SwiftCC trampolines for libswiftDispatch timer interposing.
//
// Swift's Dispatch overlay passes `self` (or the static metatype) in x20 and
// expects x20 to remain preserved across protocol-extension calls. Plain C
// functions cannot read or forward x20 reliably, so these thin wrappers
// preserve the exact Swift register ABI and delegate bookkeeping to C hooks.

.text

// OS_dispatch_source.makeTimerSource(flags:queue:)
//   in:  x0 = TimerFlags*, x1 = dispatch_queue_t (nullable), x20 = metatype
//   out: x0 = dispatch_source_t
.globl _wispr_interpose_makeTimerSource
.p2align 2
_wispr_interpose_makeTimerSource:
    stp     x29, x30, [sp, #-48]!
    mov     x29, sp
    stp     x19, x20, [sp, #16]
    str     x21, [sp, #32]

    mov     x19, x1
    bl      _$sSo18OS_dispatch_sourceC8DispatchE15makeTimerSource5flags5queueSo0a1_b1_C6_timer_pAbCE0F5FlagsV_So0a1_b1_I0CSgtFZ

    mov     x21, x0
    mov     x1, x19
    bl      _wispr_on_make_timer_source

    mov     x0, x21
    ldr     x21, [sp, #32]
    ldp     x19, x20, [sp, #16]
    ldp     x29, x30, [sp], #48
    ret

// OS_dispatch_source.resume()
//   in: x0 = Self metadata, x20 = dispatch_source_t
.globl _wispr_interpose_resume
.p2align 2
_wispr_interpose_resume:
    stp     x29, x30, [sp, #-32]!
    mov     x29, sp
    stp     x19, x20, [sp, #16]

    mov     x19, x20
    bl      _$sSo18OS_dispatch_sourceP8DispatchE6resumeyyF

    mov     x0, x19
    bl      _wispr_on_source_resume

    ldp     x19, x20, [sp, #16]
    ldp     x29, x30, [sp], #32
    ret

// OS_dispatch_source.cancel()
//   in: x0 = Self metadata, x20 = dispatch_source_t
.globl _wispr_interpose_cancel
.p2align 2
_wispr_interpose_cancel:
    stp     x29, x30, [sp, #-48]!
    mov     x29, sp
    stp     x19, x20, [sp, #16]
    str     x21, [sp, #32]

    mov     x21, x0
    mov     x19, x20
    mov     x0, x19
    bl      _wispr_on_source_cancel

    mov     x0, x21
    mov     x20, x19
    bl      _$sSo18OS_dispatch_sourceP8DispatchE6cancelyyF

    ldr     x21, [sp, #32]
    ldp     x19, x20, [sp, #16]
    ldp     x29, x30, [sp], #48
    ret
