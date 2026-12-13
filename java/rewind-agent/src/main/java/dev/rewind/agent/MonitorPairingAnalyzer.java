package dev.rewind.agent;

import org.objectweb.asm.ConstantDynamic;
import org.objectweb.asm.Opcodes;
import org.objectweb.asm.Type;
import org.objectweb.asm.tree.AbstractInsnNode;
import org.objectweb.asm.tree.FieldInsnNode;
import org.objectweb.asm.tree.IincInsnNode;
import org.objectweb.asm.tree.InvokeDynamicInsnNode;
import org.objectweb.asm.tree.JumpInsnNode;
import org.objectweb.asm.tree.LabelNode;
import org.objectweb.asm.tree.LdcInsnNode;
import org.objectweb.asm.tree.LookupSwitchInsnNode;
import org.objectweb.asm.tree.MethodInsnNode;
import org.objectweb.asm.tree.MethodNode;
import org.objectweb.asm.tree.MultiANewArrayInsnNode;
import org.objectweb.asm.tree.TableSwitchInsnNode;
import org.objectweb.asm.tree.TryCatchBlockNode;
import org.objectweb.asm.tree.VarInsnNode;

import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Map;

/**
 * Pairs every {@code MONITOREXIT} of a method with the {@code MONITORENTER} that locked the same value.
 *
 * <p>The transformer keeps the physical JVM monitor of a {@code synchronized} block: the enter site becomes
 * {@code monitorEnterRef(obj); DUP; ASTORE Lp; MONITORENTER} and each exit {@code ALOAD Lp; MONITOREXIT}, where
 * {@code Lp} holds the reference the hook returned (the object itself, or a thread-private token while the
 * scheduler models the monitor). That rewrite needs to know, for every exit, which enter it closes.
 *
 * <p>The analysis is the one HotSpot's {@code GenerateOopMap} uses to decide that a method has balanced monitors
 * (a precondition for C1/C2 compilation): reference values are identified by the instruction that produced them,
 * {@code MONITORENTER} turns every copy of its operand into a "lock value" of that site and pushes it on an
 * abstract monitor stack, {@code MONITOREXIT} must pop the same lock value, and states merge at joins and
 * exception handlers (pre-instruction state, first catch-all handler ends the search). If every reachable exit
 * resolves to exactly one site the method is {@link Result#paired paired}; otherwise the transformer uses the
 * per-call fallback shape, which is correct but leaves the method with unbalanced monitors for the JIT.
 */
final class MonitorPairingAnalyzer {
    // Cell encoding. Values >= REF_BASE are references: low 2 bits = kind, rest = id.
    private static final int UNSET = 0;
    private static final int NONREF = 1;
    private static final int VOID = 2;
    private static final int BAD = 3;
    private static final int REF_BASE = 16;
    private static final int KIND_LINE = 0;
    private static final int KIND_SLOT = 1;
    private static final int KIND_LOCK = 2;

    private static final int MAX_MONITOR_DEPTH = 64;
    private static final long MAX_STATE_CELLS = 8_000_000L;

    private MonitorPairingAnalyzer() {
    }

    static final class Result {
        final boolean paired;
        final String reason;
        final int siteCount;
        private final int[] enterSiteByOrdinal;
        private final int[] exitSiteByOrdinal;
        private final boolean[] exitCoveredByOrdinal;

        Result(boolean paired, String reason, int siteCount,
               int[] enterSiteByOrdinal, int[] exitSiteByOrdinal, boolean[] exitCoveredByOrdinal) {
            this.paired = paired;
            this.reason = reason;
            this.siteCount = siteCount;
            this.enterSiteByOrdinal = enterSiteByOrdinal;
            this.exitSiteByOrdinal = exitSiteByOrdinal;
            this.exitCoveredByOrdinal = exitCoveredByOrdinal;
        }

        /** Site index of the MONITORENTER at {@code ordinal}, or -1. */
        int enterSite(int ordinal) {
            return ordinal >= 0 && ordinal < enterSiteByOrdinal.length ? enterSiteByOrdinal[ordinal] : -1;
        }

        /** Site index closed by the MONITOREXIT at {@code ordinal} (paired methods only), or -1. */
        int exitSite(int ordinal) {
            return paired && ordinal >= 0 && ordinal < exitSiteByOrdinal.length ? exitSiteByOrdinal[ordinal] : -1;
        }

        /** Whether any exception handler covers the MONITOREXIT at {@code ordinal}. */
        boolean exitCovered(int ordinal) {
            return ordinal >= 0 && ordinal < exitCoveredByOrdinal.length && exitCoveredByOrdinal[ordinal];
        }
    }

    /**
     * @param insns real instructions of {@code m} in order (no labels, frames or line numbers); index = ordinal
     * @param labelToOrdinal ordinal of the first real instruction at or after each label
     * @return null when the method has no monitor instructions
     */
    static Result analyze(MethodNode m, List<AbstractInsnNode> insns, Map<LabelNode, Integer> labelToOrdinal) {
        int n = insns.size();
        int[] enterSite = null;
        int sites = 0;
        boolean anyExit = false;
        for (int i = 0; i < n; i++) {
            int op = insns.get(i).getOpcode();
            if (op == Opcodes.MONITORENTER) {
                if (enterSite == null) {
                    enterSite = new int[n];
                    Arrays.fill(enterSite, -1);
                }
                enterSite[i] = sites++;
            } else if (op == Opcodes.MONITOREXIT) {
                anyExit = true;
            }
        }
        if (enterSite == null && !anyExit) {
            return null;
        }
        if (enterSite == null) {
            enterSite = new int[n];
            Arrays.fill(enterSite, -1);
        }
        int[] exitSite = new int[n];
        Arrays.fill(exitSite, -1);
        boolean[] covered = new boolean[n];
        String reason;
        try {
            Analysis a = new Analysis(m, insns, labelToOrdinal, enterSite, exitSite, covered);
            reason = a.run();
        } catch (RuntimeException e) {
            reason = "analysis_error: " + e;
        }
        return new Result(reason == null, reason, sites, enterSite, exitSite, covered);
    }

    private static int ref(int kind, int id) {
        return ((id + 4) << 2) | kind;
    }

    private static boolean isRef(int v) {
        return v >= REF_BASE;
    }

    private static boolean isLock(int v) {
        return v >= REF_BASE && (v & 3) == KIND_LOCK;
    }

    private static int refId(int v) {
        return (v >>> 2) - 4;
    }

    private static final class Fail extends RuntimeException {
        private static final long serialVersionUID = 1L;

        Fail(String msg) {
            super(msg, null, false, false);
        }
    }

    private static final class Analysis {
        private final MethodNode m;
        private final List<AbstractInsnNode> insns;
        private final Map<LabelNode, Integer> labelToOrdinal;
        private final int[] enterSite;
        private final int[] exitSite;
        private final boolean[] covered;
        private final int n;
        private final int maxLocals;
        private final int maxStack;

        private final int[][] inLocals;
        private final int[][] inStack;
        private final int[] inSp;
        private final int[][] inMon;
        private final int[] inMonTop;

        // Working state.
        private final int[] locals;
        private final int[] stack;
        private int sp;
        private final int[] mon = new int[MAX_MONITOR_DEPTH];
        private int monTop;

        private int[][] handlers; // per ordinal: pairs (handlerOrdinal, catchAll ? 1 : 0)
        private final ArrayDeque<Integer> work = new ArrayDeque<>();
        private final boolean[] queued;

        Analysis(MethodNode m, List<AbstractInsnNode> insns, Map<LabelNode, Integer> labelToOrdinal,
                 int[] enterSite, int[] exitSite, boolean[] covered) {
            this.m = m;
            this.insns = insns;
            this.labelToOrdinal = labelToOrdinal;
            this.enterSite = enterSite;
            this.exitSite = exitSite;
            this.covered = covered;
            this.n = insns.size();
            this.maxLocals = Math.max(0, m.maxLocals);
            this.maxStack = Math.max(1, m.maxStack);
            this.inLocals = new int[n][];
            this.inStack = new int[n][];
            this.inSp = new int[n];
            this.inMon = new int[n][];
            this.inMonTop = new int[n];
            this.locals = new int[maxLocals];
            this.stack = new int[maxStack];
            this.queued = new boolean[n];
        }

        String run() {
            if ((long) n * (maxLocals + maxStack) > MAX_STATE_CELLS) {
                return "method_too_large";
            }
            try {
                buildHandlers();
                initEntryState();
                mergeInto(0);
                long budget = Math.max(10_000L, (long) n * 64L);
                while (!work.isEmpty()) {
                    if (--budget < 0) {
                        return "no_fixpoint";
                    }
                    int ord = work.poll();
                    queued[ord] = false;
                    step(ord);
                }
                for (int i = 0; i < n; i++) {
                    if (insns.get(i).getOpcode() != Opcodes.MONITOREXIT) {
                        continue;
                    }
                    if (inLocals[i] == null) {
                        return "unreachable_monitorexit";
                    }
                    int top = inSp[i] > 0 ? inStack[i][inSp[i] - 1] : UNSET;
                    if (!isLock(top) || inMonTop[i] == 0 || inMon[i][inMonTop[i] - 1] != top) {
                        return "unmatched_monitorexit";
                    }
                    exitSite[i] = refId(top);
                }
                return null;
            } catch (Fail f) {
                return f.getMessage();
            }
        }

        private int ordinalOf(LabelNode label) {
            Integer o = labelToOrdinal.get(label);
            if (o == null) {
                throw new Fail("unknown_label");
            }
            return o.intValue();
        }

        private void buildHandlers() {
            handlers = new int[n][];
            if (m.tryCatchBlocks == null) {
                return;
            }
            for (TryCatchBlockNode tcb : m.tryCatchBlocks) {
                int s = ordinalOf(tcb.start);
                int e = ordinalOf(tcb.end);
                int h = ordinalOf(tcb.handler);
                if (h < 0 || h >= n) {
                    throw new Fail("handler_out_of_range");
                }
                int catchAll = tcb.type == null ? 1 : 0;
                for (int i = Math.max(0, s); i < Math.min(e, n); i++) {
                    if (catchAll != 0) {
                        covered[i] = true;
                    }
                    int[] cur = handlers[i];
                    if (cur == null) {
                        handlers[i] = new int[] {h, catchAll};
                    } else {
                        int[] next = Arrays.copyOf(cur, cur.length + 2);
                        next[cur.length] = h;
                        next[cur.length + 1] = catchAll;
                        handlers[i] = next;
                    }
                }
            }
        }

        private void initEntryState() {
            Arrays.fill(locals, VOID);
            int slot = 0;
            if ((m.access & Opcodes.ACC_STATIC) == 0) {
                setLocal(slot, ref(KIND_SLOT, slot));
                slot++;
            }
            for (Type t : Type.getArgumentTypes(m.desc)) {
                int sort = t.getSort();
                if (sort == Type.OBJECT || sort == Type.ARRAY) {
                    setLocal(slot, ref(KIND_SLOT, slot));
                } else {
                    setLocal(slot, NONREF);
                    if (t.getSize() == 2) {
                        setLocal(slot + 1, NONREF);
                    }
                }
                slot += t.getSize();
            }
            sp = 0;
            monTop = 0;
        }

        private void loadState(int ord) {
            System.arraycopy(inLocals[ord], 0, locals, 0, maxLocals);
            sp = inSp[ord];
            System.arraycopy(inStack[ord], 0, stack, 0, sp);
            monTop = inMonTop[ord];
            System.arraycopy(inMon[ord], 0, mon, 0, monTop);
        }

        /** Merges the working state into the entry state of {@code ord}. */
        private void mergeInto(int ord) {
            if (ord < 0 || ord >= n) {
                throw new Fail("falls_off_code");
            }
            if (inLocals[ord] == null) {
                inLocals[ord] = Arrays.copyOf(locals, maxLocals);
                inStack[ord] = Arrays.copyOf(stack, sp);
                inSp[ord] = sp;
                inMon[ord] = Arrays.copyOf(mon, monTop);
                inMonTop[ord] = monTop;
                enqueue(ord);
                return;
            }
            if (inSp[ord] != sp) {
                throw new Fail("stack_height_mismatch");
            }
            if (inMonTop[ord] != monTop) {
                throw new Fail("monitor_depth_mismatch");
            }
            for (int i = 0; i < monTop; i++) {
                if (inMon[ord][i] != mon[i]) {
                    throw new Fail("monitor_mismatch");
                }
            }
            boolean changed = false;
            int[] dl = inLocals[ord];
            for (int i = 0; i < maxLocals; i++) {
                int merged = merge(dl[i], locals[i], i);
                if (merged != dl[i]) {
                    dl[i] = merged;
                    changed = true;
                }
            }
            int[] ds = inStack[ord];
            for (int i = 0; i < sp; i++) {
                int merged = merge(ds[i], stack[i], maxLocals + i);
                if (merged != ds[i]) {
                    ds[i] = merged;
                    changed = true;
                }
            }
            if (changed) {
                enqueue(ord);
            }
        }

        private static int merge(int a, int b, int slot) {
            if (a == b) {
                return a;
            }
            if (a == UNSET) {
                return b;
            }
            if (b == UNSET) {
                return a;
            }
            if (isRef(a) && isRef(b)) {
                return ref(KIND_SLOT, slot);
            }
            return BAD;
        }

        private void enqueue(int ord) {
            if (!queued[ord]) {
                queued[ord] = true;
                work.add(Integer.valueOf(ord));
            }
        }

        private void mergeHandlers(int ord) {
            int[] hs = handlers[ord];
            if (hs == null) {
                return;
            }
            int savedSp = sp;
            int saved0 = savedSp > 0 ? stack[0] : UNSET;
            for (int i = 0; i < hs.length; i += 2) {
                int[] savedStack = Arrays.copyOf(stack, savedSp);
                stack[0] = ref(KIND_SLOT, maxLocals);
                sp = 1;
                mergeInto(hs[i]);
                System.arraycopy(savedStack, 0, stack, 0, savedSp);
                sp = savedSp;
                if (savedSp > 0) {
                    stack[0] = saved0;
                }
                if (hs[i + 1] == 1) {
                    break;
                }
            }
        }

        private void step(int ord) {
            loadState(ord);
            mergeHandlers(ord);
            loadState(ord);
            AbstractInsnNode insn = insns.get(ord);
            int op = insn.getOpcode();
            boolean fallsThrough = exec(insn, op, ord);
            if (insn instanceof JumpInsnNode) {
                mergeInto(ordinalOf(((JumpInsnNode) insn).label));
            } else if (insn instanceof TableSwitchInsnNode) {
                TableSwitchInsnNode ts = (TableSwitchInsnNode) insn;
                mergeInto(ordinalOf(ts.dflt));
                for (LabelNode l : ts.labels) {
                    mergeInto(ordinalOf(l));
                }
            } else if (insn instanceof LookupSwitchInsnNode) {
                LookupSwitchInsnNode ls = (LookupSwitchInsnNode) insn;
                mergeInto(ordinalOf(ls.dflt));
                for (LabelNode l : ls.labels) {
                    mergeInto(ordinalOf(l));
                }
            }
            if (fallsThrough) {
                mergeInto(ord + 1);
            }
        }

        private void setLocal(int idx, int v) {
            if (idx < 0 || idx >= maxLocals) {
                throw new Fail("local_out_of_range");
            }
            locals[idx] = v;
        }

        private int getLocal(int idx) {
            if (idx < 0 || idx >= maxLocals) {
                throw new Fail("local_out_of_range");
            }
            return locals[idx];
        }

        private void push(int v) {
            if (sp >= maxStack) {
                throw new Fail("stack_overflow");
            }
            stack[sp++] = v;
        }

        private void pushN(int count, int v) {
            for (int i = 0; i < count; i++) {
                push(v);
            }
        }

        private int pop() {
            if (sp <= 0) {
                throw new Fail("stack_underflow");
            }
            return stack[--sp];
        }

        private void popN(int count) {
            for (int i = 0; i < count; i++) {
                pop();
            }
        }

        private void pushType(Type t, int ord) {
            int sort = t.getSort();
            if (sort == Type.VOID) {
                return;
            }
            if (sort == Type.OBJECT || sort == Type.ARRAY) {
                push(ref(KIND_LINE, ord));
            } else {
                pushN(t.getSize(), NONREF);
            }
        }

        private void replaceAll(int from, int to) {
            for (int i = 0; i < maxLocals; i++) {
                if (locals[i] == from) {
                    locals[i] = to;
                }
            }
            for (int i = 0; i < sp; i++) {
                if (stack[i] == from) {
                    stack[i] = to;
                }
            }
        }

        private int argCells(String desc) {
            return (Type.getArgumentsAndReturnSizes(desc) >> 2) - 1;
        }

        /** Executes one instruction on the working state; returns whether control falls through. */
        private boolean exec(AbstractInsnNode insn, int op, int ord) {
            switch (op) {
                case Opcodes.NOP:
                    return true;
                case Opcodes.ACONST_NULL:
                    push(ref(KIND_LINE, ord));
                    return true;
                case Opcodes.ICONST_M1: case Opcodes.ICONST_0: case Opcodes.ICONST_1: case Opcodes.ICONST_2:
                case Opcodes.ICONST_3: case Opcodes.ICONST_4: case Opcodes.ICONST_5:
                case Opcodes.FCONST_0: case Opcodes.FCONST_1: case Opcodes.FCONST_2:
                case Opcodes.BIPUSH: case Opcodes.SIPUSH:
                    push(NONREF);
                    return true;
                case Opcodes.LCONST_0: case Opcodes.LCONST_1: case Opcodes.DCONST_0: case Opcodes.DCONST_1:
                    pushN(2, NONREF);
                    return true;
                case Opcodes.LDC: {
                    Object c = ((LdcInsnNode) insn).cst;
                    if (c instanceof Long || c instanceof Double) {
                        pushN(2, NONREF);
                    } else if (c instanceof Integer || c instanceof Float) {
                        push(NONREF);
                    } else if (c instanceof ConstantDynamic) {
                        pushType(Type.getType(((ConstantDynamic) c).getDescriptor()), ord);
                    } else {
                        push(ref(KIND_LINE, ord));
                    }
                    return true;
                }
                case Opcodes.ILOAD: case Opcodes.FLOAD:
                    getLocal(((VarInsnNode) insn).var);
                    push(NONREF);
                    return true;
                case Opcodes.LLOAD: case Opcodes.DLOAD:
                    getLocal(((VarInsnNode) insn).var);
                    pushN(2, NONREF);
                    return true;
                case Opcodes.ALOAD:
                    push(getLocal(((VarInsnNode) insn).var));
                    return true;
                case Opcodes.IALOAD: case Opcodes.FALOAD: case Opcodes.BALOAD: case Opcodes.CALOAD: case Opcodes.SALOAD:
                    popN(2);
                    push(NONREF);
                    return true;
                case Opcodes.LALOAD: case Opcodes.DALOAD:
                    popN(2);
                    pushN(2, NONREF);
                    return true;
                case Opcodes.AALOAD:
                    popN(2);
                    push(ref(KIND_LINE, ord));
                    return true;
                case Opcodes.ISTORE: case Opcodes.FSTORE:
                    pop();
                    setLocal(((VarInsnNode) insn).var, NONREF);
                    return true;
                case Opcodes.LSTORE: case Opcodes.DSTORE: {
                    popN(2);
                    int v = ((VarInsnNode) insn).var;
                    setLocal(v, NONREF);
                    setLocal(v + 1, NONREF);
                    return true;
                }
                case Opcodes.ASTORE: {
                    int v = pop();
                    setLocal(((VarInsnNode) insn).var, v);
                    return true;
                }
                case Opcodes.IASTORE: case Opcodes.FASTORE: case Opcodes.AASTORE:
                case Opcodes.BASTORE: case Opcodes.CASTORE: case Opcodes.SASTORE:
                    popN(3);
                    return true;
                case Opcodes.LASTORE: case Opcodes.DASTORE:
                    popN(4);
                    return true;
                case Opcodes.POP:
                    pop();
                    return true;
                case Opcodes.POP2:
                    popN(2);
                    return true;
                case Opcodes.DUP: {
                    int v1 = pop();
                    push(v1);
                    push(v1);
                    return true;
                }
                case Opcodes.DUP_X1: {
                    int v1 = pop();
                    int v2 = pop();
                    push(v1);
                    push(v2);
                    push(v1);
                    return true;
                }
                case Opcodes.DUP_X2: {
                    int v1 = pop();
                    int v2 = pop();
                    int v3 = pop();
                    push(v1);
                    push(v3);
                    push(v2);
                    push(v1);
                    return true;
                }
                case Opcodes.DUP2: {
                    int v1 = pop();
                    int v2 = pop();
                    push(v2);
                    push(v1);
                    push(v2);
                    push(v1);
                    return true;
                }
                case Opcodes.DUP2_X1: {
                    int v1 = pop();
                    int v2 = pop();
                    int v3 = pop();
                    push(v2);
                    push(v1);
                    push(v3);
                    push(v2);
                    push(v1);
                    return true;
                }
                case Opcodes.DUP2_X2: {
                    int v1 = pop();
                    int v2 = pop();
                    int v3 = pop();
                    int v4 = pop();
                    push(v2);
                    push(v1);
                    push(v4);
                    push(v3);
                    push(v2);
                    push(v1);
                    return true;
                }
                case Opcodes.SWAP: {
                    int v1 = pop();
                    int v2 = pop();
                    push(v1);
                    push(v2);
                    return true;
                }
                case Opcodes.IADD: case Opcodes.ISUB: case Opcodes.IMUL: case Opcodes.IDIV: case Opcodes.IREM:
                case Opcodes.IAND: case Opcodes.IOR: case Opcodes.IXOR: case Opcodes.ISHL: case Opcodes.ISHR:
                case Opcodes.IUSHR: case Opcodes.FADD: case Opcodes.FSUB: case Opcodes.FMUL: case Opcodes.FDIV:
                case Opcodes.FREM: case Opcodes.FCMPL: case Opcodes.FCMPG:
                    popN(2);
                    push(NONREF);
                    return true;
                case Opcodes.LADD: case Opcodes.LSUB: case Opcodes.LMUL: case Opcodes.LDIV: case Opcodes.LREM:
                case Opcodes.LAND: case Opcodes.LOR: case Opcodes.LXOR: case Opcodes.DADD: case Opcodes.DSUB:
                case Opcodes.DMUL: case Opcodes.DDIV: case Opcodes.DREM:
                    popN(4);
                    pushN(2, NONREF);
                    return true;
                case Opcodes.LSHL: case Opcodes.LSHR: case Opcodes.LUSHR:
                    popN(3);
                    pushN(2, NONREF);
                    return true;
                case Opcodes.INEG: case Opcodes.FNEG: case Opcodes.I2F: case Opcodes.F2I:
                case Opcodes.I2B: case Opcodes.I2C: case Opcodes.I2S:
                    pop();
                    push(NONREF);
                    return true;
                case Opcodes.LNEG: case Opcodes.DNEG: case Opcodes.L2D: case Opcodes.D2L:
                    popN(2);
                    pushN(2, NONREF);
                    return true;
                case Opcodes.I2L: case Opcodes.I2D: case Opcodes.F2L: case Opcodes.F2D:
                    pop();
                    pushN(2, NONREF);
                    return true;
                case Opcodes.L2I: case Opcodes.L2F: case Opcodes.D2I: case Opcodes.D2F:
                    popN(2);
                    push(NONREF);
                    return true;
                case Opcodes.LCMP: case Opcodes.DCMPL: case Opcodes.DCMPG:
                    popN(4);
                    push(NONREF);
                    return true;
                case Opcodes.IINC:
                    setLocal(((IincInsnNode) insn).var, NONREF);
                    return true;
                case Opcodes.IFEQ: case Opcodes.IFNE: case Opcodes.IFLT: case Opcodes.IFGE: case Opcodes.IFGT:
                case Opcodes.IFLE: case Opcodes.IFNULL: case Opcodes.IFNONNULL:
                    pop();
                    return true;
                case Opcodes.IF_ICMPEQ: case Opcodes.IF_ICMPNE: case Opcodes.IF_ICMPLT: case Opcodes.IF_ICMPGE:
                case Opcodes.IF_ICMPGT: case Opcodes.IF_ICMPLE: case Opcodes.IF_ACMPEQ: case Opcodes.IF_ACMPNE:
                    popN(2);
                    return true;
                case Opcodes.GOTO:
                    return false;
                case Opcodes.JSR: case Opcodes.RET:
                    throw new Fail("jsr_ret");
                case Opcodes.TABLESWITCH: case Opcodes.LOOKUPSWITCH:
                    pop();
                    return false;
                case Opcodes.IRETURN: case Opcodes.FRETURN: case Opcodes.ARETURN:
                case Opcodes.LRETURN: case Opcodes.DRETURN: case Opcodes.RETURN:
                    if (monTop != 0) {
                        throw new Fail("return_with_monitor_held");
                    }
                    return false;
                case Opcodes.GETSTATIC:
                    pushType(Type.getType(((FieldInsnNode) insn).desc), ord);
                    return true;
                case Opcodes.PUTSTATIC:
                    popN(Type.getType(((FieldInsnNode) insn).desc).getSize());
                    return true;
                case Opcodes.GETFIELD:
                    pop();
                    pushType(Type.getType(((FieldInsnNode) insn).desc), ord);
                    return true;
                case Opcodes.PUTFIELD:
                    popN(Type.getType(((FieldInsnNode) insn).desc).getSize() + 1);
                    return true;
                case Opcodes.INVOKEVIRTUAL: case Opcodes.INVOKESPECIAL: case Opcodes.INVOKESTATIC:
                case Opcodes.INVOKEINTERFACE: {
                    String desc = ((MethodInsnNode) insn).desc;
                    popN(argCells(desc) + (op == Opcodes.INVOKESTATIC ? 0 : 1));
                    pushType(Type.getReturnType(desc), ord);
                    return true;
                }
                case Opcodes.INVOKEDYNAMIC: {
                    String desc = ((InvokeDynamicInsnNode) insn).desc;
                    popN(argCells(desc));
                    pushType(Type.getReturnType(desc), ord);
                    return true;
                }
                case Opcodes.NEW:
                    push(ref(KIND_LINE, ord));
                    return true;
                case Opcodes.NEWARRAY: case Opcodes.ANEWARRAY:
                    pop();
                    push(ref(KIND_LINE, ord));
                    return true;
                case Opcodes.ARRAYLENGTH: case Opcodes.INSTANCEOF:
                    pop();
                    push(NONREF);
                    return true;
                case Opcodes.ATHROW:
                    pop();
                    return false;
                case Opcodes.CHECKCAST: {
                    int v = pop();
                    push(v);
                    return true;
                }
                case Opcodes.MULTIANEWARRAY:
                    popN(((MultiANewArrayInsnNode) insn).dims);
                    push(ref(KIND_LINE, ord));
                    return true;
                case Opcodes.MONITORENTER: {
                    int v = pop();
                    if (!isRef(v)) {
                        throw new Fail("monitorenter_on_non_reference");
                    }
                    if (isLock(v)) {
                        throw new Fail("nested_redundant_lock");
                    }
                    if (monTop >= MAX_MONITOR_DEPTH) {
                        throw new Fail("monitor_depth_limit");
                    }
                    int site = enterSite[ord];
                    if (site < 0) {
                        throw new Fail("missing_enter_site");
                    }
                    int lock = ref(KIND_LOCK, site);
                    replaceAll(v, lock);
                    mon[monTop++] = lock;
                    return true;
                }
                case Opcodes.MONITOREXIT: {
                    int v = pop();
                    if (monTop == 0 || !isLock(v) || mon[monTop - 1] != v) {
                        throw new Fail("unmatched_monitorexit");
                    }
                    monTop--;
                    replaceAll(v, ref(KIND_LINE, ord));
                    return true;
                }
                default:
                    throw new Fail("unknown_opcode_" + op);
            }
        }
    }

    /** Test/diagnostic helper: analyzes every method of a class and returns (method, result) pairs. */
    static List<Object[]> analyzeAll(org.objectweb.asm.tree.ClassNode cn) {
        List<Object[]> out = new ArrayList<>();
        if (cn.methods == null) {
            return out;
        }
        for (MethodNode mn : cn.methods) {
            if (mn.instructions == null || mn.instructions.size() == 0) {
                continue;
            }
            List<AbstractInsnNode> real = new ArrayList<>();
            Map<LabelNode, Integer> l2o = new java.util.HashMap<>();
            for (AbstractInsnNode insn = mn.instructions.getFirst(); insn != null; insn = insn.getNext()) {
                if (insn instanceof LabelNode) {
                    l2o.put((LabelNode) insn, Integer.valueOf(real.size()));
                } else if (insn.getOpcode() >= 0) {
                    real.add(insn);
                }
            }
            Result r = analyze(mn, real, l2o);
            if (r != null) {
                out.add(new Object[] {mn, r});
            }
        }
        return out;
    }
}
