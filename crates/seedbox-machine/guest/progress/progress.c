/* Automatic application progress, including shared libraries and JIT code.
 * Each thread charges one PV syscall per configured number of counted block entries.
 * The budget is part of execution semantics, not a performance setting.
 *
 * On AArch64 the patched translator implements software exclusive reservations.
 * Host-only retries stay inside one mangled store instruction, below this
 * client's block accounting. Guest boundaries invalidate a reservation. A
 * progress syscall between the application's load and store keeps it unless
 * something else returned to user mode meanwhile (checkpoint_and_dispatch).
 *
 * The exclusive monitor is not the only state a host interruption touches: a
 * host exception also wakes WFE/WFI, so a spin loop that waits would iterate,
 * and be charged, a host-dependent number of times. With one guest CPU and
 * interrupts delivered at deterministic rendezvous points, waiting gains the
 * application nothing, so this client rewrites those hints to NOP before the
 * translator sees them.
 *
 * On x86-64 the machine hides RDRAND and RDSEED from CPUID, but an AMD host
 * cannot trap them: code that executes them regardless would read host
 * entropy. This client replaces every RDRAND and RDSEED, of each operand size,
 * with a draw from the guest kernel's getrandom, which is seeded from the
 * machine's RNG stream. The result always succeeds: CF is set, OF, SF, ZF, AF
 * and PF are cleared, and the destination is written with the architectural
 * width (a 32-bit write zero-extends, a 16-bit write keeps the upper bits).
 * Each draw is one guest syscall and is charged like any other.
 */
/* Inline instruction and operand accessors: block building runs this client
 * on every new block, and process start-up is mostly block building. */
#define DR_FAST_IR
#include "dr_api.h"

#include "budget.h"

static reg_t block_budget;
static reg_id_t budget_segment;
/* On x86-64 the budget is in the BUDGET slot. SCRATCH (RCX; JRCXZ tests it
 * without flags) holds it while a block charges, its application value waiting
 * in the SPILL slot, and is restored before the block's first application
 * instruction. AArch64 keeps the budget in X18 (see below). */
#ifdef AARCH64
/* APP18 holds the application's X18 and BSAVE the budget inside a window;
 * RESUME and RELOAD pass the exhaustion stub's state to the routine, whose
 * entry is in DISPATCH (see below). LENT holds the application's value of a
 * register that stands in for X18. */
enum { APP18, BSAVE, RESUME, RELOAD, DISPATCH, LENT, TLS_WORDS };
#else
enum {
    BUDGET,
    SPILL,
    RESUME,
    /* The exhaustion routine's entry. */
    DISPATCH,
    TLS_WORDS
};
#endif
static uint budget_offset;
/* The client's own note values: DynamoRIO reserves only the top of the range
 * (DR_NOTE_FIRST_RESERVED), and nothing else in the process inserts notes. */
enum { NOTE_BASE = 0x5eed0000 };
/* Notes mark the instructions during which SCRATCH's application value is only
 * in SPILL, without allocating labels: DynamoRIO's own heap growth is charged
 * to the guest, so instrumentation must not change it. Each kind has one note
 * per register index (scratch_index). Charge instructions carry HELD, or SPANS
 * when the window continues through application instructions to the one that
 * overwrites a dead scratch register, which carries LAST. */
#ifndef AARCH64
enum { HELD, SPANS, LAST, NOTE_KINDS, NOTE_REGISTERS = 32 };
static ptr_uint_t scratch_notes;
#endif
static byte *dispatch_routine;
static size_t dispatch_size;
#ifdef X86_64
static ptr_int_t entropy_note;
#endif

#ifndef AARCH64
static reg_t *budget(void)
{
    return (reg_t *)((byte *)dr_get_dr_segment_base(budget_segment) + budget_offset);
}
#endif

static uint slot(uint word)
{
    return budget_offset + word * sizeof(reg_t);
}

/* The first argument of a progress getpid. The guest kernel counts timer
 * ticks that interrupt such a call's charge as user time. */
#define SEEDBOX_PROGRESS_MARK 0x5eedb0c5L

#ifdef X86_64
static void checkpoint_and_dispatch(void)
{
    byte *base = dr_get_dr_segment_base(budget_segment);
    app_pc resume = *(app_pc *)(base + slot(RESUME));
    *budget() = block_budget;
    long result;
    __asm__ volatile("syscall" : "=a"(result) : "a"(39L), "D"(SEEDBOX_PROGRESS_MARK)
                     : "rcx", "r11", "memory", "cc");
    DR_ASSERT(result > 0);
    /* The block resumes from its start and charges again: refund that entry,
     * including when the configured budget is one or UINT32_MAX. */
    ++*budget();
    void *context = dr_get_current_drcontext();
    dr_mcontext_t machine = { sizeof(machine), DR_MC_ALL };
    DR_ASSERT(dr_get_mcontext(context, &machine));
    machine.pc = resume;
    dr_redirect_execution(&machine);
    DR_ASSERT(false);
}

/* Emit the expensive context-save/call sequence once, outside the code cache.
 * It uses the executing thread's TLS and DR stack, not the emitter's context.
 * It goes back into the code cache only at an entry from dr_redirect_entry(),
 * which DR refuses while a synchronization, flush or signal is pending, and
 * through DR's own routine, which leaves for the dispatcher if a signal has
 * arrived since.
 *
 * An exhausted block left before restoring RCX, so the routine restores it
 * before the clean call saves the application's state. */
static void emit_dispatch(void *context)
{
    instrlist_t *routine = instrlist_create(context);
    instr_t *end = INSTR_CREATE_label(context);
    instrlist_meta_append(routine, end);
    dr_insert_read_raw_tls(context, routine, end, budget_segment, slot(SPILL), DR_REG_RCX);
    dr_insert_clean_call_ex(context, routine, end, (void *)checkpoint_and_dispatch,
        DR_CLEANCALL_READS_APP_CONTEXT | DR_CLEANCALL_ALWAYS_OUT_OF_LINE, 0);
    dispatch_size = dr_page_size();
    dispatch_routine = dr_nonheap_alloc(dispatch_size,
        DR_MEMPROT_READ | DR_MEMPROT_WRITE | DR_MEMPROT_EXEC);
    DR_ASSERT(dispatch_routine != NULL);
    byte *shared = dispatch_routine;
    size_t length = 0;
    for (instr_t *instruction = instrlist_first(routine); instruction != NULL;
         instruction = instr_get_next(instruction))
        length += instr_length(context, instruction);
    DR_ASSERT(shared + length <= dispatch_routine + dispatch_size);
    byte *last = instrlist_encode(context, routine, shared, true);
    DR_ASSERT(last != NULL && last <= dispatch_routine + dispatch_size);
    instrlist_clear_and_destroy(context, routine);
    DR_ASSERT(dr_memory_protect(dispatch_routine, dispatch_size,
                               DR_MEMPROT_READ | DR_MEMPROT_EXEC));
}

static void thread_init(void *context)
{
    /* The initial thread initializes the routine before application execution. */
    if (dispatch_routine == NULL)
        emit_dispatch(context);
    byte *base = dr_get_dr_segment_base(budget_segment);
    dr_set_tls_field(context, base);
    *budget() = block_budget;
    *(byte **)(base + slot(DISPATCH)) = dispatch_routine;
}

static uint scratch_index(reg_id_t reg)
{
    DR_ASSERT(reg == DR_REG_RCX);
    return 0;
}

static reg_id_t scratch_register(uint index)
{
    (void)index;
    return DR_REG_RCX;
}

static void *scratch_note(uint kind, reg_id_t reg)
{
    return (void *)(scratch_notes + kind * NOTE_REGISTERS + scratch_index(reg));
}

/* NULL translations keep the charge instructions from being relocation points,
 * but the scratch window also covers application instructions when the scratch
 * register is dead: a fault there must report the application's value. Repair
 * it when DR reconstructs an instruction list; stored translation tables have
 * no list and remain PC-only inside the window (this client never asks DR to
 * store them, and DR's code copies are rebuilt as lists). */
static bool restore_scratch(void *context, bool restore_memory,
                            dr_restore_state_info_t *info)
{
    (void)restore_memory;
    byte *pc = info->fragment_info.cache_start_pc;
    if (info->fragment_info.ilist == NULL || pc == NULL || !info->raw_mcontext_valid)
        return true;
    reg_id_t held = DR_REG_NULL;
    bool spanning = false;
    for (instr_t *instruction = instrlist_first(info->fragment_info.ilist);
         instruction != NULL && pc <= info->raw_mcontext->pc;
         instruction = instr_get_next(instruction)) {
        int length = instr_length(context, instruction);
        if (length == 0)
            continue;
        ptr_uint_t note = (ptr_uint_t)instr_get_note(instruction) - scratch_notes;
        bool inside = spanning;
        bool last = false;
        if (note < NOTE_KINDS * NOTE_REGISTERS) {
            uint kind = note / NOTE_REGISTERS;
            reg_id_t reg = scratch_register(note % NOTE_REGISTERS);
            if (kind == LAST)
                last = spanning && reg == held;
            else {
                held = reg;
                inside = true;
                spanning = kind == SPANS;
            }
        }
        if (pc == info->raw_mcontext->pc) {
            if (inside) {
                byte *base = dr_get_tls_field(context);
                reg_set_value(held, info->mcontext, *(reg_t *)(base + slot(SPILL)));
            }
            break;
        }
        if (last)
            spanning = false;
        pc += length;
    }
    return true;
}

/* Insert the budget decrement and checkpoint call before `where`. */
static void charge_before(void *context, instrlist_t *block, instr_t *where)
{
    instr_t *overwrite = NULL;
    const reg_id_t SCRATCH = DR_REG_RCX;
    instr_t *skip = INSTR_CREATE_label(context);
    dr_insert_write_raw_tls(context, block, where, budget_segment, slot(SPILL), SCRATCH);
    instr_t *saved = instr_get_prev(where);
    dr_insert_read_raw_tls(context, block, where, budget_segment, slot(BUDGET), SCRATCH);
    /* LEA and JRCXZ leave every application flag untouched, including OF/DF. */
    instrlist_meta_preinsert(block, where, INSTR_CREATE_lea(context,
        opnd_create_reg(SCRATCH),
        opnd_create_base_disp(SCRATCH, DR_REG_NULL, 0, -1, OPSZ_lea)));
    dr_insert_write_raw_tls(context, block, where, budget_segment, slot(BUDGET), SCRATCH);
    instr_t *slow = INSTR_CREATE_label(context);
    /* JRCXZ has only a short displacement: its target skips one jump. */
    instrlist_meta_preinsert(block, where,
        INSTR_CREATE_jecxz(context, opnd_create_instr(slow)));
    instrlist_meta_preinsert(block, where,
        INSTR_CREATE_jmp(context, opnd_create_instr(skip)));
    instrlist_meta_preinsert(block, where, slow);
    /* The first instruction may be an entropy label, which carries the
     * application PC of the instruction it precedes. */
    app_pc resume = instr_get_app_pc(instrlist_first_app(block));
    DR_ASSERT(resume != NULL);
    instrlist_insert_mov_immed_ptrsz(context, (ptr_int_t)resume, opnd_create_reg(SCRATCH),
                                     block, where, NULL, NULL);
    dr_insert_write_raw_tls(context, block, where, budget_segment, slot(RESUME), SCRATCH);
    instrlist_meta_preinsert(block, where, INSTR_CREATE_jmp_ind(context,
        dr_raw_tls_opnd(context, budget_segment, slot(DISPATCH))));
    instrlist_meta_preinsert(block, where, skip);
    (void)overwrite;
    dr_insert_read_raw_tls(context, block, where, budget_segment, slot(SPILL), SCRATCH);
    void *note = scratch_note(HELD, SCRATCH);
    for (instr_t *held = instr_get_next(saved); held != where; held = instr_get_next(held))
        instr_set_note(held, note);
}
#elif defined(AARCH64)
/* AArch64 keeps the budget in X18 (dr_reserve_x18()): DynamoRIO treats X18 as
 * an application register, so cache exits and entries, clean calls and signal
 * interruptions carry the budget like any application value, and a block
 * charges with `sub x18, x18, #1; cbz x18, tail` and no memory access. The
 * application's own X18 lives in the APP18 slot:
 *
 * - A block whose application instructions name X18 renames it in them to
 *   another register R (a borrow, borrow_for_x18()): `ldr R, [APP18]` before
 *   the first, if it reads X18, and `str R, [APP18]` after the last that
 *   writes it. X18 keeps the budget. R is a register the block is about to
 *   overwrite, often the destination of the last instruction that names X18,
 *   or else one the block does not name, reloaded after them. Either way R's
 *   own value is saved in LENT first.
 * - Otherwise (a branch on X18, a system call between its users, an
 *   instruction DynamoRIO rewrites) the block swaps X18 in around them, a
 *   window: `str x18, [BSAVE]; ldr x18, [APP18]` before the first, and
 *   `str x18, [APP18]` (only if the block writes it); `ldr x18, [BSAVE]` after
 *   the last. Inside the window the application code runs unchanged. A window
 *   never contains a system call, whose signal barrier can leave the
 *   fragment, and closes before a block's final branch.
 * - A final CBZ, CBNZ, TBZ or TBNZ on X18 tests it inside the window with the
 *   inverted meta branch and leaves through an unconditional exit on each side
 *   after closing the window.
 * - DynamoRIO takes the target of BR, BLR or RET on X18 from APP18, puts APP18
 *   in signal frames, restores it from sigreturn frames (the register keeps the
 *   current budget, as the TLS counter did), and starts each new thread with
 *   X18 = the budget and its parent's APP18.
 *
 * The exhaustion stub is the block's cold tail (DR_NOTE_COLD_TAIL), after its
 * last exit: the charge's branch falls through on every entry but the one that
 * spends the budget. A taken branch right after the one that entered the block
 * cost a fetch cycle per block. */

/* Notes on the client's instructions and labels, for restore_x18(). Each
 * takes effect after its instruction. */
enum {
    /* A window's load of APP18: the register holds the application's X18. */
    W_OPEN,
    W_CLOSE,
    W_ALONE,
    W_STUB,
    /* A borrow's store of the application's X18, and the label after an
     * earlier write of it: APP18 is stale from there to the store. */
    W_STORE,
    W_DIRTY,
    /* The borrowed register holds its application value again: a label, or
     * the reload from LENT. */
    W_END,
    /* Marks nothing, but lets the charge count the instruction without a
     * side table. */
    W_META,
    /* Plus a register's index: it is borrowed, with its application value in
     * LENT. */
    W_SAVED,
    X18_NOTES = W_SAVED + 31
};
static ptr_uint_t x18_notes;
static reg_id_t stolen_register;
enum { ENTRY_INSTRS = 2, ENTRY_BYTES = ENTRY_INSTRS * 4 };

static void *x18_note(uint kind)
{
    return (void *)(x18_notes + kind);
}

static void checkpoint_and_dispatch(void)
{
    byte *base = dr_get_dr_segment_base(budget_segment);
    void *context = dr_get_current_drcontext();
    app_pc resume = *(app_pc *)(base + slot(RESUME));
    DR_ASSERT(resume != NULL);
    /* The routine's entry already reloaded X18 with the budget plus one: the
     * block resumes from its start and charges again. */
    register long number __asm__("x8") = 172;
    register long result __asm__("x0") = SEEDBOX_PROGRESS_MARK;
    ptr_uint_t epoch_before, epoch_after;
    /* The guest kernel advances TPIDRRO_EL0 on each return to user mode, and a
     * load-exclusive's reservation lapses with it. This call stands for the
     * application's compute: unless something else ran meanwhile, the
     * application keeps its reservation, or at a budget of one block a retry
     * loop with a block boundary between its exclusives would never finish. */
    __asm__ volatile("mrs %1, tpidrro_el0\n\tsvc #0\n\tmrs %2, tpidrro_el0"
                     : "+r"(result), "=&r"(epoch_before), "=r"(epoch_after)
                     : "r"(number) : "memory", "cc");
    DR_ASSERT(result > 0);
    dr_keep_exclusive_reservation(context, epoch_before, epoch_after);
    if (dr_redirect_entry(context, resume) != NULL)
        return;
    dr_mcontext_t machine = { sizeof(machine), DR_MC_ALL };
    DR_ASSERT(dr_get_mcontext(context, &machine));
    machine.pc = resume;
    dr_redirect_execution(&machine);
    DR_ASSERT(false);
}

/* The entry, then the clean call and DynamoRIO's redirect routine. The entry
 * reloads X18 with the budget plus one, which the clean call saves with the
 * application state. */
static void emit_dispatch(void *context)
{
    instrlist_t *routine = instrlist_create(context);
    instr_t *end = INSTR_CREATE_label(context);
    instrlist_meta_append(routine, end);
    dr_insert_clean_call_ex(context, routine, end, (void *)checkpoint_and_dispatch,
        DR_CLEANCALL_READS_APP_CONTEXT | DR_CLEANCALL_ALWAYS_OUT_OF_LINE, 0);
    dispatch_size = dr_page_size();
    dispatch_routine = dr_nonheap_alloc(dispatch_size,
        DR_MEMPROT_READ | DR_MEMPROT_WRITE | DR_MEMPROT_EXEC);
    DR_ASSERT(dispatch_routine != NULL);
    byte *shared = dispatch_routine + ENTRY_BYTES;
    byte *last = instrlist_encode(context, routine, shared, true);
    DR_ASSERT(last != NULL && last <= dispatch_routine + dispatch_size);
    instrlist_clear_and_destroy(context, routine);
    instrlist_t *entry = instrlist_create(context);
    instrlist_meta_append(entry, INSTR_CREATE_ldr(context, opnd_create_reg(DR_REG_X18),
        dr_raw_tls_opnd(context, budget_segment, slot(RELOAD))));
    instrlist_meta_append(entry, INSTR_CREATE_b(context, opnd_create_pc(shared)));
    DR_ASSERT(instrlist_encode(context, entry, dispatch_routine, false) == shared);
    instrlist_clear_and_destroy(context, entry);
    last = dr_emit_redirect_entry_routine(context, last,
                                          (size_t)(dispatch_routine + dispatch_size - last));
    DR_ASSERT(last != NULL);
    for (byte *line = dispatch_routine; line < last; line += 4)
        __asm__ volatile("dc cvau, %0" : : "r"(line) : "memory");
    __asm__ volatile("dsb ish" : : : "memory");
    for (byte *line = dispatch_routine; line < last; line += 4)
        __asm__ volatile("ic ivau, %0" : : "r"(line) : "memory");
    __asm__ volatile("dsb ish\n\tisb" : : : "memory");
    DR_ASSERT(dr_memory_protect(dispatch_routine, dispatch_size,
                               DR_MEMPROT_READ | DR_MEMPROT_EXEC));
}

static void thread_init(void *context)
{
    if (dispatch_routine == NULL)
        emit_dispatch(context);
    byte *base = dr_get_dr_segment_base(budget_segment);
    dr_set_tls_field(context, base);
    /* X18 itself starts at the budget (dr_reserve_x18()). */
    *(reg_t *)(base + slot(RELOAD)) = block_budget + 1;
    *(byte **)(base + slot(DISPATCH)) = dispatch_routine;
}

/* The X registers an instruction reads and writes. Address registers of a
 * memory destination are reads; a predicated write also counts as a read. */
static void gpr_uses(instr_t *instruction, uint *reads, uint *writes);
static instr_t *slot_instr(void *context, bool store, reg_id_t reg, uint word, uint note);
static uint encode_one(void *context, instr_t *instruction, byte *pc);

/* Whether `word` is the charge's branch, `cbz x18, tail`. */
static bool charge_branch(uint word)
{
    return (word & 0xff00001fu) == 0xb4000012u;
}

/* restore_x18() for a translation DynamoRIO makes from stored tables, which
 * has no instruction list (a fragment built with stored translations, or a
 * flushed one under -safe_translate_flushed): the same state from the
 * fragment's own code, which a thread inside it keeps mapped. The client's
 * accesses are the only ones to its slots, and the charge has one layout:
 * `sub; cbz tail; body; tail: stub`. A borrow ends at its reload from LENT, or at
 * the first write of the register that no store to APP18 follows: a write
 * before that store is the application's X18 (renamed), and the store comes
 * after the last of them. */
static bool restore_x18_from_code(void *context, dr_restore_state_info_t *info)
{
    enum { LOAD_APP, STORE_APP, LOAD_BUDGET, LOAD_LENT, STORE_LENT, KINDS };
    static const uint words[KINDS] = { APP18, APP18, BSAVE, LENT, LENT };
    uint kinds[KINDS];
    uint *start = (uint *)info->fragment_info.cache_start_pc;
    uint *stop = (uint *)info->raw_mcontext->pc;
    for (uint kind = 0; kind < KINDS; kind++) {
        kinds[kind] = encode_one(context, slot_instr(context, kind == STORE_APP ||
                                                     kind == STORE_LENT, DR_REG_X0,
                                                     words[kind], W_META), (byte *)start);
    }
    /* Before the charge's branch nothing is open; a fragment without the
     * charge is not this client's. */
    if (stop < start + 2 || !charge_branch(start[1]))
        return true;
    uint *tail = start + 1 + (start[1] >> 5 & 0x7ffffu);
    byte *base = dr_get_tls_field(context);
    if (stop >= tail) {
        info->mcontext->r18 = 1;
        return true;
    }
    bool inside = false, dirty = false, stored = false;
    uint borrowed = 31;
    for (uint *pc = start + 2; pc < stop; pc++) {
        uint kind = *pc & ~31u, reg = *pc & 31u;
        if (reg == 18 && kind == kinds[LOAD_APP])
            inside = true;
        else if (reg == 18 && kind == kinds[LOAD_BUDGET])
            inside = false;
        else if (reg != 18 && kind == kinds[STORE_LENT]) {
            borrowed = reg;
            dirty = stored = false;
        } else if (reg == borrowed && kind == kinds[LOAD_LENT])
            borrowed = 31;
        else if (reg == borrowed && kind == kinds[STORE_APP]) {
            dirty = false;
            stored = true;
        } else if (borrowed != 31 && !(reg == borrowed && kind == kinds[LOAD_APP])) {
            instr_t instruction;
            uint reads = 0, writes = 0;
            instr_init(context, &instruction);
            if (decode(context, (byte *)pc, &instruction) != NULL)
                gpr_uses(&instruction, &reads, &writes);
            instr_free(context, &instruction);
            if ((writes & 1u << borrowed) == 0)
                continue;
            /* The body ends at its first unconditional branch. */
            bool follows = false;
            for (uint *next = pc + 1; !stored && !follows && next < tail &&
                 (*next & 0xfc000000u) != 0x14000000u && (*next & 0xfffffc1fu) != 0xd61f0000u;
                 next++)
                follows = *next == (kinds[STORE_APP] | borrowed);
            if (follows)
                dirty = true;
            else
                borrowed = 31;
        }
    }
    /* At the reload of the budget the register still holds the application's
     * X18, on either side of a final branch on it. */
    if (inside || *stop == (kinds[LOAD_BUDGET] | 18u)) {
        *(reg_t *)(base + slot(APP18)) = info->mcontext->r18;
        info->mcontext->r18 = *(reg_t *)(base + slot(BSAVE));
    }
    if (borrowed != 31) {
        reg_id_t reg = DR_REG_X0 + (reg_id_t)borrowed;
        if (dirty || *stop == (kinds[STORE_APP] | borrowed))
            *(reg_t *)(base + slot(APP18)) = reg_get_value(reg, info->mcontext);
        reg_set_value(reg, info->mcontext, *(reg_t *)(base + slot(LENT)));
    }
    return true;
}

/* Inside a window the register holds the application's X18 and BSAVE the
 * budget: the translated state takes the budget, and APP18 the application's
 * live value. While a register is borrowed its application value is in LENT,
 * and it holds the application's X18, which APP18 takes if it has been written
 * since the last store.
 *
 * DynamoRIO translates a pc at the charge's branch or in the exhaustion stub
 * to the block's start, whose charge would run again: the translated X18
 * undoes this entry's decrement. In the stub that is one (the decrement left
 * zero, and the stub has since overwritten X18), so a resumed block enters the
 * stub at once, as the interrupted one would have. Both are client pcs that
 * DynamoRIO answers as a pc only: no synchronization relocates a thread there,
 * and a signal there waits for the dispatcher. */
static bool restore_x18(void *context, bool restore_memory, dr_restore_state_info_t *info)
{
    byte *pc = info->fragment_info.cache_start_pc;
    (void)restore_memory;
    if (pc == NULL || !info->raw_mcontext_valid)
        return true;
    if (info->raw_mcontext->pc == pc + 4 && charge_branch(*(uint *)(pc + 4))) {
        info->mcontext->r18++;
        return true;
    }
    if (info->fragment_info.ilist == NULL)
        return restore_x18_from_code(context, info);
    bool inside = false, dirty = false;
    reg_id_t borrowed = DR_REG_NULL;
    for (instr_t *instruction = instrlist_first(info->fragment_info.ilist);
         instruction != NULL && pc <= info->raw_mcontext->pc;
         instruction = instr_get_next(instruction)) {
        int length = instr_length(context, instruction);
        ptr_uint_t note = (ptr_uint_t)instr_get_note(instruction) - x18_notes;
        if (note >= X18_NOTES)
            note = X18_NOTES;
        if (length != 0 && pc == info->raw_mcontext->pc) {
            byte *base = dr_get_tls_field(context);
            if (note == W_STUB)
                info->mcontext->r18 = 1;
            else if (inside || note == W_ALONE) {
                *(reg_t *)(base + slot(APP18)) = info->mcontext->r18;
                info->mcontext->r18 = *(reg_t *)(base + slot(BSAVE));
            }
            if (borrowed != DR_REG_NULL) {
                if (dirty || note == W_STORE)
                    *(reg_t *)(base + slot(APP18)) = reg_get_value(borrowed, info->mcontext);
                reg_set_value(borrowed, info->mcontext, *(reg_t *)(base + slot(LENT)));
            }
            break;
        }
        if (note == W_OPEN)
            inside = true;
        else if (note == W_CLOSE)
            inside = false;
        else if (note == W_DIRTY)
            dirty = true;
        else if (note == W_STORE)
            dirty = false;
        else if (note == W_END)
            borrowed = DR_REG_NULL;
        else if (note >= W_SAVED && note < X18_NOTES)
            borrowed = DR_REG_X0 + (reg_id_t)(note - W_SAVED);
        pc += length;
    }
    return true;
}

static void unsupported(const char *what, app_pc pc)
{
    dr_fprintf(STDERR, "seedbox progress: unsupported use of x18 at " PFX ": %s\n", pc,
               what);
    dr_abort();
}

static bool names_x18(instr_t *instruction)
{
    return !instr_valid(instruction) || instr_get_opcode(instruction) == OP_xx ||
        instr_uses_reg(instruction, DR_REG_X18);
}

static bool writes_x18(instr_t *instruction)
{
    return !instr_valid(instruction) || instr_get_opcode(instruction) == OP_xx ||
        instr_writes_to_reg(instruction, DR_REG_X18, DR_QUERY_INCLUDE_COND_DSTS);
}

static instr_t *slot_instr(void *context, bool store, reg_id_t reg, uint word, uint note)
{
    opnd_t memory = dr_raw_tls_opnd(context, budget_segment, slot(word));
    instr_t *instruction = store ? INSTR_CREATE_str(context, memory, opnd_create_reg(reg))
                                 : INSTR_CREATE_ldr(context, opnd_create_reg(reg), memory);
    instr_set_note(instruction, x18_note(note));
    return instruction;
}

static instr_t *window_instr(void *context, instrlist_t *block, instr_t *where, bool store,
                             uint word, uint note)
{
    instr_t *instruction = slot_instr(context, store, DR_REG_X18, word, note);
    if (where == NULL)
        instrlist_meta_append(block, instruction);
    else
        instrlist_meta_preinsert(block, where, instruction);
    return instruction;
}

static void label_after(void *context, instrlist_t *block, instr_t *after, uint note)
{
    instr_t *label = INSTR_CREATE_label(context);
    instr_set_note(label, x18_note(note));
    instrlist_meta_postinsert(block, after, label);
}

/* Open a window before `where` (NULL: at the end). */
static void open_window(void *context, instrlist_t *block, instr_t *where)
{
    window_instr(context, block, where, true, BSAVE, W_META);
    window_instr(context, block, where, false, APP18, W_OPEN);
}

static void close_window(void *context, instrlist_t *block, instr_t *where, bool written)
{
    if (written)
        window_instr(context, block, where, true, APP18, W_META);
    window_instr(context, block, where, false, BSAVE, W_CLOSE);
}

/* Bit n stands for Xn (or Wn). Other registers have no bit. */
static uint gpr_bit(reg_id_t reg)
{
    if (reg >= DR_REG_X0 && reg <= DR_REG_X30)
        return 1u << (reg - DR_REG_X0);
    if (reg >= DR_REG_W0 && reg <= DR_REG_W30)
        return 1u << (reg - DR_REG_W0);
    return 0;
}

static void gpr_uses(instr_t *instruction, uint *reads, uint *writes)
{
    *reads = *writes = 0;
    for (int i = 0; i < instr_num_srcs(instruction); i++) {
        opnd_t operand = instr_get_src(instruction, i);
        if (opnd_is_reg(operand))
            *reads |= gpr_bit(opnd_get_reg(operand));
        else if (!opnd_is_immed(operand)) {
            for (int j = 0; j < opnd_num_regs_used(operand); j++)
                *reads |= gpr_bit(opnd_get_reg_used(operand, j));
        }
    }
    for (int i = 0; i < instr_num_dsts(instruction); i++) {
        opnd_t operand = instr_get_dst(instruction, i);
        if (opnd_is_reg(operand))
            *writes |= gpr_bit(opnd_get_reg(operand));
        else {
            for (int j = 0; j < opnd_num_regs_used(operand); j++)
                *reads |= gpr_bit(opnd_get_reg_used(operand, j));
        }
    }
    if (instr_is_predicated(instruction))
        *reads |= *writes;
}

/* Whether DynamoRIO keeps `instruction` as it is: it adds nothing around it,
 * so nothing of its own runs between the client's instructions. The excluded
 * kinds are those it mangles, and the system and exception classes whole. */
static bool plain(instr_t *instruction)
{
    if (!instr_valid(instruction) || instr_get_opcode(instruction) == OP_xx ||
        !instr_raw_bits_valid(instruction))
        return false;
    uint word = instr_get_raw_word(instruction, 0);
    return (word & 0xffc00000u) != 0xd5000000u && (word & 0xff000000u) != 0xd4000000u &&
        !instr_is_cti(instruction) && !instr_has_rel_addr_reference(instruction) &&
        !instr_is_exclusive_load(instruction) && !instr_is_exclusive_store(instruction) &&
        !instr_uses_reg(instruction, stolen_register) &&
        instr_get_opcode(instruction) != OP_ld64b;
}

/* Whether X18 can be renamed to `reg` in `instruction`. */
static bool renames(void *context, instr_t *instruction, reg_id_t reg)
{
    instr_t *copy = instr_clone(context, instruction);
    instr_replace_reg_resize(copy, DR_REG_X18, reg);
    bool possible = !instr_uses_reg(copy, DR_REG_X18) && instr_is_encoding_possible(copy);
    instr_destroy(context, copy);
    return possible;
}

/* Rename X18, in the application instructions `first` to `last` that name it,
 * to a register R that holds the application's X18 there, so X18 keeps the
 * budget: a window's reload of the budget would put a store and a load on the
 * one dependency chain every block shares.
 *
 * - R is a register no instruction names from `first` until one at or after
 *   `last` that writes it without reading it (`end`), if the block has one: its
 *   application value is dead in between, except to a signal handler.
 * - Otherwise R is a register the window does not name, reloaded after
 *   `last`: one the block does not name at all, so nothing in it waits for the
 *   reload, else one it wrote earlier without reading.
 *
 * R's application value is always saved in LENT before `first`, whether or not
 * an instruction up to `end` can fault: a translation at any of them (a fault,
 * a suspension, a signal) reports it from there.
 *
 * APP18 is stored after the last write of X18; restore_x18() stores it for a
 * translation in between. Returns false, with the block unchanged, if an
 * instruction from `first` to `last` is not plain or names every register. */
static bool borrow_for_x18(void *context, instrlist_t *block, instr_t *first, instr_t *last)
{
    const uint x18 = gpr_bit(DR_REG_X18);
    const uint all = 0x7fffffffu & ~(x18 | gpr_bit(stolen_register));
    uint named = 0, reads = 0, writes = 0;
    bool loads = false;
    instr_t *first_write = NULL, *last_write = NULL;
    for (instr_t *instruction = first;; instruction = instr_get_next_app(instruction)) {
        if (!plain(instruction))
            return false;
        gpr_uses(instruction, &reads, &writes);
        if (instruction == first)
            loads = (reads & x18) != 0;
        if ((writes & x18) != 0) {
            if (first_write == NULL)
                first_write = instruction;
            last_write = instruction;
        }
        if (instruction == last)
            break;
        named |= reads | writes;
    }
    /* A register that is dead: the last user's own destination, unless that
     * user also writes X18, or the destination of a later instruction. */
    uint dead = last_write == last ? 0 : writes & ~reads & ~named & all;
    uint seen = named | reads | writes;
    instr_t *end = last;
    while (dead == 0) {
        end = instr_get_next_app(end);
        if (end == NULL || !plain(end))
            break;
        gpr_uses(end, &reads, &writes);
        dead = writes & ~reads & ~seen & all;
        seen |= reads | writes;
    }
    bool reload = dead == 0;
    uint choice = dead;
    if (reload) {
        uint window = named, defined = 0, block_names = 0;
        bool earlier = true;
        gpr_uses(last, &reads, &writes);
        window |= reads | writes;
        for (instr_t *instruction = instrlist_first_app(block); instruction != NULL;
             instruction = instr_get_next_app(instruction)) {
            if (instruction == first)
                earlier = false;
            if (!instr_valid(instruction) || instr_get_opcode(instruction) == OP_xx) {
                block_names = ~0u;
                continue;
            }
            gpr_uses(instruction, &reads, &writes);
            block_names |= reads | writes;
            if (earlier)
                defined |= writes & ~reads;
        }
        choice = ~block_names & all;
        if (choice == 0)
            choice = defined & ~window & all;
        if (choice == 0)
            choice = ~window & all;
        if (choice == 0)
            return false;
        end = last;
    }
    uint index = (uint)__builtin_ctz(choice);
    reg_id_t reg = DR_REG_X0 + index;
    for (instr_t *instruction = first;; instruction = instr_get_next_app(instruction)) {
        if (instr_uses_reg(instruction, DR_REG_X18) && !renames(context, instruction, reg))
            return false;
        if (instruction == last)
            break;
    }
    if (reload)
        instrlist_meta_postinsert(block, end, slot_instr(context, false, reg, LENT, W_END));
    else
        label_after(context, block, end, W_END);
    if (last_write != NULL) {
        instrlist_meta_postinsert(block, last_write,
                                  slot_instr(context, true, reg, APP18, W_STORE));
        if (first_write != last_write)
            label_after(context, block, first_write, W_DIRTY);
    }
    for (instr_t *instruction = first;; instruction = instr_get_next_app(instruction)) {
        if (instr_uses_reg(instruction, DR_REG_X18)) {
            app_pc pc = instr_get_app_pc(instruction);
            instr_replace_reg_resize(instruction, DR_REG_X18, reg);
            instr_set_translation(instruction, pc);
        }
        if (instruction == last)
            break;
    }
    instrlist_meta_preinsert(block, first,
                             slot_instr(context, true, reg, LENT, W_SAVED + index));
    if (loads)
        instrlist_meta_preinsert(block, first, slot_instr(context, false, reg, APP18, W_META));
    return true;
}

static bool is_cbr(int opcode)
{
    return opcode == OP_cbz || opcode == OP_cbnz || opcode == OP_tbz || opcode == OP_tbnz;
}

/* Route the block's application uses of X18 through APP18 (see above). */
static void route_x18(void *context, instrlist_t *block)
{
    instr_t *final = instrlist_last_app(block);
    bool open = false, written = false;
    instr_t *first_user = NULL, *last_user = NULL;
    for (instr_t *instruction = instrlist_first_app(block); instruction != NULL;
         instruction = instr_get_next_app(instruction)) {
        if (names_x18(instruction)) {
            if (first_user == NULL)
                first_user = instruction;
            last_user = instruction;
        }
    }
    if (last_user == NULL || borrow_for_x18(context, block, first_user, last_user))
        return;
    for (instr_t *instruction = instrlist_first_app(block), *next; instruction != NULL;
         instruction = next) {
        next = instr_get_next_app(instruction);
        bool user = names_x18(instruction);
        app_pc pc = instr_get_app_pc(instruction);
        if (instruction == final && instr_is_cti(instruction) && user) {
            int opcode = instr_get_opcode(instruction);
            if (instr_is_mbr(instruction)) {
                /* DynamoRIO takes the target from APP18; an authentication
                 * modifier in X18 would read the budget. */
                for (int i = 1; i < instr_num_srcs(instruction); i++) {
                    if (opnd_uses_reg(instr_get_src(instruction, i), DR_REG_X18))
                        unsupported("pointer authentication modifier", pc);
                }
                if (open)
                    close_window(context, block, instruction, written);
                return;
            }
            if (!is_cbr(opcode))
                unsupported("branch", pc);
            if (!open)
                open_window(context, block, instruction);
            if (written)
                window_instr(context, block, instruction, true, APP18, W_META);
            instr_t *not_taken = INSTR_CREATE_label(context);
            instr_t *test;
            int inverse = opcode == OP_cbz ? OP_cbnz : opcode == OP_cbnz ? OP_cbz
                : opcode == OP_tbz ? OP_tbnz : OP_tbz;
            if (opcode == OP_cbz || opcode == OP_cbnz)
                test = instr_create_0dst_2src(context, inverse, opnd_create_instr(not_taken),
                                              instr_get_src(instruction, 1));
            else
                test = instr_create_0dst_3src(context, inverse, opnd_create_instr(not_taken),
                                              instr_get_src(instruction, 1),
                                              instr_get_src(instruction, 2));
            instr_set_note(test, x18_note(W_META));
            instrlist_meta_preinsert(block, instruction, test);
            window_instr(context, block, instruction, false, BSAVE, W_CLOSE);
            instr_t *jump = INSTR_CREATE_b(context, instr_get_target(instruction));
            instr_set_translation(jump, pc);
            instrlist_preinsert(block, instruction, jump);
            instrlist_meta_preinsert(block, instruction, not_taken);
            window_instr(context, block, instruction, false, BSAVE, W_ALONE);
            instr_t *fall = INSTR_CREATE_b(context, opnd_create_pc(pc + 4));
            instr_set_translation(fall, pc);
            instrlist_preinsert(block, instruction, fall);
            instrlist_remove(block, instruction);
            instr_destroy(context, instruction);
            return;
        }
        if (instruction == final && user &&
            (instr_is_cti(instruction) || instr_is_syscall(instruction) ||
             instr_is_interrupt(instruction) || instr_get_opcode(instruction) == OP_ic_ivau))
            unsupported("block-ending instruction", pc);
        if (instr_is_syscall(instruction) || instr_is_interrupt(instruction) ||
            (instruction == final && !user)) {
            /* A system call's signal barrier can leave the fragment; a final
             * instruction may be or become an exit. */
            if (open)
                close_window(context, block, instruction, written);
            open = written = false;
            if (instruction == final || instruction == last_user)
                return;
            continue;
        }
        if (user && !open) {
            open_window(context, block, instruction);
            open = true;
        }
        if (user && writes_x18(instruction))
            written = true;
        if (instruction == last_user) {
            close_window(context, block, next, written);
            return;
        }
    }
}

/* The charge's fixed instructions as raw words for X18, encoded once by
 * DynamoRIO's encoder: process start-up is mostly block building, and creating,
 * scanning and encoding a dozen instructions per block was a fifth of it (as
 * the scratch-register charge found). Inserted
 * raw meta instructions keep their notes and NULL translations (the pinned
 * fork's raw-meta fix). Threads may race to fill the words: they write the same
 * values, and `raw_encoded` is published after them. */
enum { RAW_SUB, RAW_STORE_RESUME, RAW_LOAD_DISPATCH, RAW_BR, RAW_COUNT };
static uint raw_words[RAW_COUNT];
static bool raw_encoded;

static uint encode_one(void *context, instr_t *instruction, byte *pc)
{
    uint word = 0;
    DR_ASSERT(instr_encode_to_copy(context, instruction, (byte *)&word, pc) ==
              (byte *)&word + sizeof(word));
    instr_destroy(context, instruction);
    return word;
}

/* MOVZ for the low halfword, then MOVK for each other nonzero halfword: the
 * sequence instrlist_insert_mov_immed_ptrsz() inserts for X18. */
static uint mov_raw(ptr_uint_t value, uint *words)
{
    uint count = 0;
    words[count++] = 0xd2800000u | (uint)(value & 0xffff) << 5 | 18u;
    for (uint half = 1; half < 4; half++) {
        uint bits = (uint)(value >> (16 * half) & 0xffff);
        if (bits != 0)
            words[count++] = 0xf2800000u | half << 21 | bits << 5 | 18u;
    }
    return count;
}

static void encode_raw(void *context)
{
    byte *pc = (byte *)raw_words; /* Any address: none of these is PC-relative. */
    instrlist_t *list = instrlist_create(context);
    opnd_t x18 = opnd_create_reg(DR_REG_X18);
    instrlist_meta_append(list, INSTR_CREATE_sub(context, x18, x18, OPND_CREATE_INT(1)));
    dr_insert_write_raw_tls(context, list, NULL, budget_segment, slot(RESUME), DR_REG_X18);
    dr_insert_read_raw_tls(context, list, NULL, budget_segment, slot(DISPATCH), DR_REG_X18);
    instrlist_meta_append(list, INSTR_CREATE_br(context, x18));
    uint at = 0;
    for (instr_t *instruction = instrlist_first(list), *next; instruction != NULL;
         instruction = next) {
        next = instr_get_next(instruction);
        instrlist_remove(list, instruction);
        raw_words[at++] = encode_one(context, instruction, pc);
    }
    DR_ASSERT(at == RAW_COUNT);
    instrlist_destroy(context, list);
    /* Check the MOV encodings against the encoder's. */
    ptr_uint_t sample = 0x0000ffffa5a5c3c3ull | (ptr_uint_t)0x1234 << 48;
    uint movs[4];
    DR_ASSERT(mov_raw(sample, movs) == 4);
    for (uint half = 0; half < 4; half++) {
        instr_t *mov = half == 0
            ? INSTR_CREATE_movz(context, x18, OPND_CREATE_INT16(sample & 0xffff),
                                OPND_CREATE_INT8(0))
            : INSTR_CREATE_movk(context, x18, OPND_CREATE_INT16(sample >> (16 * half) & 0xffff),
                                OPND_CREATE_INT8(16 * half));
        DR_ASSERT(encode_one(context, mov, pc) == movs[half]);
    }
    __atomic_store_n(&raw_encoded, true, __ATOMIC_RELEASE);
}

static instr_t *insert_raw(void *context, instrlist_t *block, instr_t *where, uint word,
                           void *note)
{
    instr_t *instruction = instr_build_bits(context, OP_UNDECODED, 4);
    instr_set_raw_word(instruction, 0, word);
    instr_set_note(instruction, note);
    instrlist_meta_preinsert(block, where, instruction);
    return instruction;
}

/* Insert the budget decrement before `where`, and the exhaustion stub as the
 * block's cold tail: DynamoRIO puts the block's final exit before the
 * DR_NOTE_COLD_TAIL label, so the tail follows the body's last exit. The stub
 * stores the block's start, where the routine resumes it. */
static void charge_before(void *context, instrlist_t *block, instr_t *where)
{
    app_pc resume = instr_get_app_pc(instrlist_first_app(block));
    DR_ASSERT(resume != NULL);
    if (!__atomic_load_n(&raw_encoded, __ATOMIC_ACQUIRE))
        encode_raw(context);
    instr_t *tail = INSTR_CREATE_label(context);
    instr_set_note(tail, (void *)DR_NOTE_COLD_TAIL);
    insert_raw(context, block, where, raw_words[RAW_SUB], NULL);
    instrlist_meta_preinsert(block, where, INSTR_CREATE_cbz(context, opnd_create_instr(tail),
                                                            opnd_create_reg(DR_REG_X18)));
    instrlist_meta_append(block, tail);
    void *stub = x18_note(W_STUB);
    uint movs[4];
    uint mov_count = mov_raw((ptr_uint_t)resume, movs);
    for (uint i = 0; i < mov_count; i++)
        insert_raw(context, block, NULL, movs[i], stub);
    insert_raw(context, block, NULL, raw_words[RAW_STORE_RESUME], stub);
    insert_raw(context, block, NULL, raw_words[RAW_LOAD_DISPATCH], stub);
    insert_raw(context, block, NULL, raw_words[RAW_BR], stub);
}
#else
#error Unsupported progress architecture
#endif

#ifdef X86_64
/* Deterministic replacement for RDRAND/RDSEED: guest getrandom, never host
 * entropy. Runs as a clean call, so every application register and flag is
 * saved; only the destination and the arithmetic flags change. */
static void entropy(reg_id_t destination, uint bytes)
{
    uint64 value = 0;
    for (size_t done = 0; done < sizeof(value);) {
        long result;
        __asm__ volatile("syscall" : "=a"(result)
                         : "a"(318L), "D"((byte *)&value + done),
                           "S"(sizeof(value) - done), "d"(0L)
                         : "rcx", "r11", "memory", "cc");
        DR_ASSERT(result > 0 || result == -4 /* EINTR */);
        if (result > 0)
            done += (size_t)result;
    }
    void *context = dr_get_current_drcontext();
    dr_mcontext_t machine = { sizeof(machine), DR_MC_INTEGER | DR_MC_CONTROL };
    DR_ASSERT(dr_get_mcontext(context, &machine));
    reg_id_t full = reg_to_pointer_sized(destination);
    reg_t written = (reg_t)value;
    if (bytes == 4)
        written = (uint)value;
    else if (bytes == 2)
        written = (reg_get_value(full, &machine) & ~(reg_t)0xffff) | (ushort)value;
    else
        DR_ASSERT(bytes == 8);
    reg_set_value(full, &machine, written);
    machine.xflags &= ~(reg_t)(EFLAGS_OF | EFLAGS_SF | EFLAGS_ZF | EFLAGS_AF | EFLAGS_PF);
    machine.xflags |= EFLAGS_CF;
    DR_ASSERT(dr_set_mcontext(context, &machine));
}
#endif

/* Rewrite nondeterministic application instructions before instrumentation.
 * Each replacement NOP keeps the original translation, so faults and signals
 * in the block still map to the application PC. */
static dr_emit_flags_t rewrite(void *context, void *tag, instrlist_t *block,
                               bool trace, bool translating)
{
    for (instr_t *instruction = instrlist_first_app(block); instruction != NULL;
         instruction = instr_get_next_app(instruction)) {
        int opcode = instr_get_opcode(instruction);
#ifdef AARCH64
        /* Wait hints become NOP. */
        if (opcode != OP_wfe && opcode != OP_wfi && opcode != OP_wfet && opcode != OP_wfit)
            continue;
#else
        /* Hardware entropy becomes a labelled NOP; the insertion pass puts the
         * guest-entropy clean call at the label. */
        if (opcode != OP_rdrand && opcode != OP_rdseed)
            continue;
        opnd_t destination = instr_get_dst(instruction, 0);
        DR_ASSERT(opnd_is_reg(destination));
        instr_t *label = INSTR_CREATE_label(context);
        instr_set_note(label, (void *)entropy_note);
        /* The label keeps the original translation too: it is the block's
         * first application instruction when the entropy instruction began
         * the block, and the budget charge resumes from that PC. */
        instr_set_translation(label, instr_get_app_pc(instruction));
        dr_instr_label_data_t *data = instr_get_label_data_area(label);
        data->data[0] = (ptr_uint_t)opnd_get_reg(destination);
        data->data[1] = (ptr_uint_t)opnd_size_in_bytes(opnd_get_size(destination));
        instrlist_preinsert(block, instruction, label);
#endif
        instr_t *nop = INSTR_CREATE_nop(context);
        instr_set_translation(nop, instr_get_app_pc(instruction));
        instrlist_replace(block, instruction, nop);
        instr_destroy(context, instruction);
        instruction = nop;
    }
#ifdef AARCH64
    route_x18(context, block);
#endif
    return DR_EMIT_DEFAULT;
}

/* One block event in place of drmgr's phases, with the same effect: the
 * rewrite, then the charge before the list's first instruction, predicated
 * like it (drmgr's auto-predication), then the entropy calls. drmgr's last
 * pass, which makes an application CTI with an instruction target meta, finds
 * none here: the rewrite's branches target PCs. Per block drmgr took a lock,
 * copied its callback lists and called back for every instruction, a few
 * percent of block building. */
static dr_emit_flags_t block_event(void *context, void *tag, instrlist_t *block,
                                   bool trace, bool translating)
{
    dr_emit_flags_t flags = rewrite(context, tag, block, trace, translating);
    instr_t *first = instrlist_first(block);
    if (first == NULL)
        return flags;
    instrlist_set_auto_predicate(block, instr_get_predicate(first));
    charge_before(context, block, first);
    instrlist_set_auto_predicate(block, DR_PRED_NONE);
#ifdef X86_64
    for (instr_t *instruction = first, *next; instruction != NULL; instruction = next) {
        next = instr_get_next(instruction);
        if (instr_is_label(instruction) &&
            instr_get_note(instruction) == (void *)entropy_note) {
            /* The budget scratch is already restored before this call. */
            dr_instr_label_data_t *data = instr_get_label_data_area(instruction);
            instrlist_set_auto_predicate(block, instr_get_predicate(instruction));
            dr_insert_clean_call(context, block, instruction, (void *)entropy, false, 2,
                                 OPND_CREATE_INT32((int)data->data[0]),
                                 OPND_CREATE_INT32((int)data->data[1]));
            instrlist_set_auto_predicate(block, DR_PRED_NONE);
        }
    }
#endif
    return flags;
}

static void finished(void)
{
    DR_ASSERT(dr_raw_tls_cfree(budget_offset, TLS_WORDS));
    if (dispatch_routine != NULL)
        dr_nonheap_free(dispatch_routine, dispatch_size);
    dispatch_routine = NULL;
}

DR_EXPORT void dr_client_main(client_id_t id, int argc, const char *argv[])
{
    uint32_t parsed_budget;
    if (argc != 3 || !seedbox_progress_budget(argv[1], argv[2], &parsed_budget)) {
        dr_fprintf(STDERR, "seedbox progress: expected --blocks-per-progress-call with a positive u32\n");
        dr_abort();
        return;
    }
    /* Both supported ISAs use a 64-bit raw TLS word. Never encode the budget
     * as an instruction immediate: the entire u32 range fits in reg_t. */
    block_budget = (reg_t)parsed_budget;
    DR_ASSERT(dr_raw_tls_calloc(&budget_segment, &budget_offset, TLS_WORDS, 0));
#ifdef AARCH64
    DR_ASSERT(dr_reserve_x18(slot(APP18), block_budget));
    stolen_register = dr_get_stolen_reg();
    x18_notes = NOTE_BASE;
    dr_register_restore_state_ex_event(restore_x18);
#else
    scratch_notes = NOTE_BASE;
    dr_register_restore_state_ex_event(restore_scratch);
#endif
    dr_register_thread_init_event(thread_init);
#ifdef X86_64
    entropy_note = NOTE_BASE + NOTE_KINDS * NOTE_REGISTERS;
#endif
    dr_register_bb_event(block_event);
    dr_register_exit_event(finished);
}
