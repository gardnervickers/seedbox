// CoreCLR probes for the PV translator: tiered compilation (tier 0, call
// counting, tier 1 with profile-guided optimization, on-stack replacement)
// through interface stub dispatch, shared generics and hardware-fault
// exceptions; the generational, compacting collector with card-marking write barriers while other threads run
// and must be suspended; and reverse P/Invoke from pthreads the runtime did not
// create, each attached on its first callback and detached when it exits.
//
// There is no untranslated control run on the application path, so the image
// judges itself. The driver (no arguments) runs every scenario in its own child
// process and compares each emitted value with the expected value or activity
// floor in Scenarios. Every concurrent result is recomputed by one thread, so
// no expected value depends on scheduling, and the floors (methods the runtime
// compiled a second time to promote them, collections per generation, callbacks
// arriving from native threads) fail a run that silently stopped exercising the
// runtime.
//
// Usage: clrruntime | clrruntime scenario NAME
using System.Diagnostics;
using System.Diagnostics.Tracing;
using System.Numerics;
using System.Runtime;
using System.Runtime.CompilerServices;
using System.Runtime.InteropServices;
using System.Runtime.Intrinsics;
using System.Text;

static class Fz
{
    // One fixed seed keeps every expected value a property of this source.
    public const ulong Seed = 1588635011;

    public static void Emit(string key, object value) => Console.WriteLine($"{key} {value}");

    public static void Fail(string message)
    {
        Console.WriteLine("FAIL " + message);
        Environment.Exit(1);
    }

    public static ulong Mix(ulong h, ulong x)
    {
        h = (h ^ x) * 0x100000001b3UL;
        return h ^ (h >> 29);
    }

    public static ulong Next(ref ulong x)
    {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        return x;
    }
}

interface IOp { long Apply(long x); }
sealed class AddOp : IOp { readonly long k; public AddOp(long k) { this.k = k; } public long Apply(long x) => x + k; }
sealed class MulOp : IOp { readonly long k; public MulOp(long k) { this.k = k; } public long Apply(long x) => (x * k) | 1; }
sealed class XorOp : IOp { readonly int k; public XorOp(int k) { this.k = k; } public long Apply(long x) => x ^ (x >> k); }
sealed class RotOp : IOp { readonly int k; public RotOp(int k) { this.k = k; } public long Apply(long x) => (long)BitOperations.RotateLeft((ulong)x, k); }
struct NotOp : IOp { public long Apply(long x) => ~x; }
sealed class DivOp : IOp { readonly long k; public DivOp(long k) { this.k = k; } public long Apply(long x) => x / k + x % k + 0x1234567; }

abstract class Animal
{
    public abstract int Legs(int x);
    public virtual int Weight(int x) => x;
}
sealed class Dog : Animal { public override int Legs(int x) => x + 4; }
sealed class Bird : Animal { public override int Legs(int x) => x + 2; public override int Weight(int x) => x / 2; }
class Snake : Animal { public override int Legs(int x) => x; public override int Weight(int x) => x * 3; }
sealed class Boa : Snake { public override int Weight(int x) => base.Weight(x) + 7; }

// The runtime's own report of every method it loads: `MethodLoadVerbose`
// carries the optimization tier the method was compiled at in bits 7 and up of
// MethodFlags, so a run can count what the just-in-time compiler produced
// rather than infer it.
//
// The runtime provider is a native event source, so its events reach a managed
// listener through EventPipe's buffered dispatch rather than on the thread that
// wrote them. Inside a simulated guest, where this scenario's whole run takes
// about twelve milliseconds of guest time, that dispatch has not run by the
// time the scenario ends: every tier reads zero while JitInfo still reports a
// hundred methods compiled. On a host the two agree.
sealed class JitWatch : EventListener
{
    public readonly long[] Tiers = new long[16];

    protected override void OnEventSourceCreated(EventSource source)
    {
        // Keyword 0x10 is the runtime provider's JIT keyword.
        if (source.Name == "Microsoft-Windows-DotNETRuntime")
            EnableEvents(source, EventLevel.Verbose, (EventKeywords)0x10);
    }

    protected override void OnEventWritten(EventWrittenEventArgs written)
    {
        if (written.EventName == null || !written.EventName.StartsWith("MethodLoadVerbose")) return;
        int at = written.PayloadNames?.IndexOf("MethodFlags") ?? -1;
        if (at < 0) return;
        Interlocked.Increment(ref Tiers[(Convert.ToUInt32(written.Payload[at]) >> 7) & 0xf]);
    }

    // The manifest's tiers: 2 Optimized, 3 QuickJitted, 4 OptimizedTier1,
    // 5 OptimizedTier1OSR, 6 QuickJittedInstrumented, 7 OptimizedTier1Instrumented.
    public long Tier0 => Tiers[3] + Tiers[6];
    public long Tier1 => Tiers[4] + Tiers[5] + Tiers[7];
    public long Osr => Tiers[5];
}

static class Tier
{
    // Generic math over value types: one instantiation per type.
    static T Sum<T>(ReadOnlySpan<T> s) where T : INumber<T>
    {
        T acc = T.Zero;
        foreach (var v in s) acc += v;
        return acc;
    }

    // Shared canonical code for reference types, with runtime generic lookups.
    static int Count<T>(List<T> l, Func<T, bool> pred) where T : class
    {
        int n = 0;
        foreach (var v in l) if (pred(v)) n++;
        return n;
    }

    // A null string dereference is a SIGSEGV the runtime turns into an
    // exception; so are the array and division faults below.
    [MethodImpl(MethodImplOptions.NoInlining)]
    static int Faults(int i, string s, int[] arr, object o)
    {
        int r = 0;
        try { r += s.Length; } catch (NullReferenceException) { r += 1000; }
        try { r += arr[i]; } catch (IndexOutOfRangeException) { r += 2000; }
        try { r += 100 / (i % 5); } catch (DivideByZeroException) { r += 3000; }
        try { r += ((string)o).Length; } catch (InvalidCastException) { r += 4000; }
        try { r += checked(int.MaxValue - 10 + i % 20); } catch (OverflowException) { r += 5000; }
        return r;
    }

    // Called once per phase: its loops start in tier-0 code and reach optimized
    // code by on-stack replacement, while its callees are promoted by call
    // counting.
    static ulong Kernel(ulong seed, int n)
    {
        ulong x = seed, h = 14695981039346656037UL;
        IOp[] ops = { new AddOp(3), new MulOp(5), new XorOp(7), new RotOp(11), new NotOp(), new DivOp(9) };
        Animal[] zoo = { new Dog(), new Bird(), new Snake(), new Boa() };
        long acc = 1;
        for (int i = 0; i < n; i++)
        {
            ulong r = Fz.Next(ref x);
            acc = ops[(int)(r % 6)].Apply(acc);
            var a = zoo[(int)((r >> 8) % 4)];
            acc += a.Legs((int)(r >> 16) & 0xff) + a.Weight((int)(r >> 24) & 0xff);
            if ((r & 0xff) == 0) h = Fz.Mix(h, (ulong)acc);
        }
        h = Fz.Mix(h, (ulong)acc);

        Span<int> ints = stackalloc int[256];
        Span<double> doubles = stackalloc double[256];
        long[] longs = new long[256];
        for (int i = 0; i < 256; i++)
        {
            ulong r = Fz.Next(ref x);
            ints[i] = (int)(r % 100000);
            // Eighths of a small integer: exact in binary, so the sum below is
            // one exact value on either architecture.
            doubles[i] = (r % 1000) / 8.0;
            longs[i] = (long)(r >> 3);
        }
        h = Fz.Mix(h, (ulong)Sum<int>(ints));
        h = Fz.Mix(h, (ulong)(long)(Sum<double>(doubles) * 8));
        h = Fz.Mix(h, (ulong)Sum<long>(longs));

        var strs = new List<string>();
        for (int i = 0; i < 2000; i++) strs.Add((Fz.Next(ref x) % 5000).ToString());
        h = Fz.Mix(h, (ulong)Count(strs, s => s.Length == 3));
        h = Fz.Mix(h, (ulong)Enumerable.Range(0, 5000).Select(v => v * 3).Where(v => v % 7 != 0).Sum());
        var dict = new Dictionary<string, int>();
        foreach (var s in strs) dict[s] = dict.TryGetValue(s, out int c) ? c + 1 : 1;
        h = Fz.Mix(h, (ulong)dict.Count);
        foreach (var kv in dict.OrderBy(kv => kv.Key, StringComparer.Ordinal).Take(50))
            h = Fz.Mix(h, (ulong)(kv.Key.Length * 31 + kv.Value));

        var va = Vector128.Create((int)x, 2, 3, 4);
        var vb = Vector128.Create(5, 6, 7, (int)(x >> 32));
        for (int i = 0; i < 5000; i++) va = Vector128.Xor(va + vb, Vector128.ShiftLeft(va, 1));
        h = Fz.Mix(h, (uint)Vector128.Sum(va));

        int[] arr = new int[8];
        for (int i = 0; i < 100; i++)
            h = Fz.Mix(h, (ulong)Faults(i % 16, (i & 3) == 0 ? null : "abc", arr, (i & 1) == 0 ? "s" : (object)i));

        var sb = new StringBuilder();
        for (int i = 0; i < 3000; i++) sb.Append((char)('a' + (int)(Fz.Next(ref x) % 26))).Append(i % 10);
        foreach (char c in sb.ToString()) h = Fz.Mix(h, c);
        return h;
    }

    // A short method called many times: tier 0, then tier 1 once call counting
    // finishes.
    [MethodImpl(MethodImplOptions.NoInlining)]
    static ulong Small(ulong x)
    {
        ulong h = x;
        for (int i = 0; i < 64; i++) h = Fz.Mix(h, (ulong)i * x);
        return h;
    }

    public static void Run()
    {
        const int n = 30000;
        using var watch = new JitWatch();
        ulong seed = Fz.Seed | 1;
        ulong first = Kernel(seed, n);
        ulong small = 0;
        for (int phase = 0; phase < 3; phase++)
        {
            ulong s = 0;
            for (int i = 0; i < 3000; i++) s = Fz.Mix(s, Small(seed + (ulong)i));
            if (phase == 0) small = s;
            else if (s != small) Fz.Fail($"tier small phase {phase}: {s:x16}, phase 0: {small:x16}");
            // Cooperative pacing; completion does not prove tier-1 installation.
            Thread.Yield();
            ulong again = Kernel(seed, n);
            if (again != first) Fz.Fail($"tier kernel phase {phase}: {again:x16}, first: {first:x16}");
        }
        Fz.Emit("kernel", first.ToString("x16"));
        Fz.Emit("small", small.ToString("x16"));

        // The same kernel on three threads at once, against a sequential run.
        var want = new ulong[3];
        for (int t = 0; t < 3; t++) want[t] = Kernel(seed + (ulong)t * 2, n / 2);
        var got = new ulong[3];
        var threads = new Thread[3];
        for (int t = 0; t < 3; t++)
        {
            int k = t;
            threads[t] = new Thread(() => got[k] = Kernel(seed + (ulong)k * 2, n / 2));
            threads[t].Start();
        }
        foreach (var th in threads) th.Join();
        for (int t = 0; t < 3; t++)
            if (got[t] != want[t]) Fz.Fail($"tier thread {t}: {got[t]:x16}, want {want[t]:x16}");
        ulong h = 0;
        foreach (var v in got) h = Fz.Mix(h, v);
        Fz.Emit("threads", h.ToString("x16"));
        Fz.Emit("tier0", watch.Tier0);
        Fz.Emit("tier1", watch.Tier1);
        Fz.Emit("osr", watch.Osr);
        Fz.Emit("compiled", JitInfo.GetCompiledMethodCount());
    }
}

sealed class Node
{
    public Node Next;
    public Node[] Kids;
    public long Val;
    public byte[] Blob;
}

sealed class Finalized
{
    public static int Count;
    public long Pad1, Pad2;
    ~Finalized() { Interlocked.Increment(ref Count); }
}

static class Gc
{
    // A seeded mutation sequence on a graph promoted to the oldest generation,
    // so every young node stored into an old one goes through the card-marking
    // write barrier.
    static ulong Mutate(ulong seed, int ops, bool collect)
    {
        ulong x = seed;
        var old = new Node[4096];
        for (int i = 0; i < old.Length; i++) old[i] = new Node { Val = i, Kids = new Node[4] };
        if (collect)
        {
            GC.Collect();
            GC.Collect();
        }
        for (int i = 0; i < ops; i++)
        {
            ulong r = Fz.Next(ref x);
            var o = old[(int)(r % 4096)];
            switch ((r >> 12) % 8)
            {
                case 0: case 1: case 2:
                    o.Kids[(r >> 16) % 4] = new Node { Val = (long)r, Next = o.Kids[(r >> 18) % 4] };
                    break;
                case 3: o.Next = old[(int)((r >> 20) % 4096)]; break;
                case 4: o.Kids[(r >> 16) % 4] = null; break;
                case 5:
                    {
                        var b = old[(int)(r % 256)];
                        b.Blob = new byte[(r >> 24) % 32 == 0
                            ? 85_000 + (int)((r >> 30) % 40_000)
                            : 1 + (int)((r >> 30) % 2000)];
                        b.Blob[0] = (byte)r;
                        b.Blob[^1] = (byte)(r >> 8);
                        break;
                    }
                case 6: o.Val = o.Val * 31 + (long)(r & 0xffff); break;
                case 7:
                    if (collect && (r >> 40) % 1024 == 0)
                    {
                        if ((r >> 50) % 4 == 0)
                            GCSettings.LargeObjectHeapCompactionMode = GCLargeObjectHeapCompactionMode.CompactOnce;
                        GC.Collect((int)((r >> 52) % 3), GCCollectionMode.Forced, true, ((r >> 55) & 1) == 1);
                    }
                    break;
            }
        }
        ulong h = 0;
        foreach (var o in old)
        {
            h = Fz.Mix(h, (ulong)o.Val);
            h = Fz.Mix(h, (ulong)(o.Next?.Val ?? -1));
            foreach (var k in o.Kids)
            {
                int d = 0;
                for (var c = k; c != null && d < 8; c = c.Next, d++) h = Fz.Mix(h, (ulong)c.Val);
                h = Fz.Mix(h, (ulong)d);
            }
            if (o.Blob != null)
                h = Fz.Mix(h, (ulong)o.Blob.Length << 16 | (ulong)o.Blob[0] << 8 | o.Blob[^1]);
        }
        return h;
    }

    [MethodImpl(MethodImplOptions.NoInlining)]
    static WeakReference[] Garbage(int n)
    {
        var weak = new WeakReference[n];
        for (int i = 0; i < n; i++)
        {
            new Finalized { Pad1 = i };
            weak[i] = new WeakReference(new Node { Val = i });
        }
        return weak;
    }

    public static unsafe void Run()
    {
        const int ops = 20000;
        ulong seed = Fz.Seed | 1;
        var want = new ulong[3];
        for (int t = 0; t < 3; t++) want[t] = Mutate(seed + (ulong)t, ops, false);

        // Three mutators while this thread keeps forcing compacting collections
        // over a pinned array and a pinned handle.
        var got = new ulong[3];
        var threads = new Thread[3];
        for (int t = 0; t < 3; t++)
        {
            int k = t;
            threads[t] = new Thread(() => got[k] = Mutate(seed + (ulong)k, ops, true));
            threads[t].Start();
        }
        byte[] pinned = GC.AllocateArray<byte>(4096, pinned: true);
        var handleTarget = new byte[4096];
        var handle = GCHandle.Alloc(handleTarget, GCHandleType.Pinned);
        // At most 64 collections alongside the mutators, and then a join rather
        // than a spin: a blocking compacting collection of the whole heap costs
        // enough that collecting until the mutators finish would make the
        // scenario's length the collector's choice.
        for (int rounds = 0; rounds < 64 && threads.Any(th => th.IsAlive); rounds++)
        {
            fixed (byte* p = pinned)
            {
                byte* q = (byte*)handle.AddrOfPinnedObject();
                for (int i = 0; i < 4096; i++) { p[i] = (byte)(i + rounds); q[i] = (byte)(i ^ rounds); }
                GC.Collect(2, GCCollectionMode.Forced, true, true);
                for (int i = 0; i < 4096; i++)
                    if (p[i] != (byte)(i + rounds) || handleTarget[i] != (byte)(i ^ rounds))
                        Fz.Fail($"gc pinned byte {i} changed");
            }
        }
        foreach (var th in threads) th.Join();
        handle.Free();
        for (int t = 0; t < 3; t++)
            if (got[t] != want[t]) Fz.Fail($"gc mutator {t}: {got[t]:x16}, want {want[t]:x16}");
        ulong h = 0;
        foreach (var v in got) h = Fz.Mix(h, v);
        Fz.Emit("mutate", h.ToString("x16"));

        const int n = 500;
        var weak = Garbage(n);
        GC.Collect();
        GC.WaitForPendingFinalizers();
        GC.Collect();
        Fz.Emit("finalized", Finalized.Count);
        Fz.Emit("weak_alive", weak.Count(w => w.IsAlive));
        for (int gen = 0; gen <= 2; gen++) Fz.Emit($"collections{gen}", GC.CollectionCount(gen));
    }
}

// Reverse P/Invoke: pthreads created by the native helper (libclrfz.so,
// clrfz.c) call [UnmanagedCallersOnly] methods with eleven integer and nine
// floating-point arguments, so some of each go on the stack and the runtime
// attaches each new thread on its first call and detaches it when it exits.
// Each callback holds live managed references across a nested P/Invoke (which
// may call a second callback) while managed threads force compacting
// collections; the helper checks every result against its model and the
// callbacks check that every reference still holds its contents.
static unsafe class ReversePInvoke
{
    const string Lib = "clrfz";

    [DllImport(Lib)] static extern long fz_clr_threads(IntPtr cb, int threads, int calls, long seed, int inl, out long mismatch);
    [DllImport(Lib)] static extern long fz_clr_leaf(long x, double y);
    [DllImport(Lib)] static extern void fz_clr_set_leaf(IntPtr cb);

    sealed class Payload
    {
        public readonly int Index;
        public readonly long[] Data;
        public readonly string Text;
        public Payload(int index)
        {
            Index = index;
            Data = new long[16 + index % 48];
            for (int i = 0; i < Data.Length; i++)
                Data[i] = (long)((ulong)index * 0x9E3779B97F4A7C15UL + (ulong)i);
            Text = "p" + index.ToString("x");
        }
        public bool Intact(int index)
        {
            if (Index != index || Text != "p" + index.ToString("x") || Data.Length != 16 + index % 48)
                return false;
            for (int i = 0; i < Data.Length; i++)
                if (Data[i] != (long)((ulong)index * 0x9E3779B97F4A7C15UL + (ulong)i)) return false;
            return true;
        }
    }

    static readonly Payload[] Roots = new Payload[256];
    static long refBad, callbacks, nativeCallbacks, leafCallbacks, attached;

    // A thread's statics start out empty, so the first callback on each thread
    // the runtime had to attach counts once and only once.
    [ThreadStatic] static bool seen;

    // Collections asked for by callbacks and done. The guest has one processor,
    // so a collector that only competed for it might run once in a whole batch.
    const int CallbacksPerCollection = 32;
    static long requested, collected;

    static void Collect()
    {
        long ticket = Interlocked.Increment(ref requested);
        while (Volatile.Read(ref collected) < ticket) Thread.Yield();
    }

    [UnmanagedCallersOnly]
    static long Leaf2(long x, double y)
    {
        Interlocked.Increment(ref leafCallbacks);
        var junk = new byte[(int)((ulong)x % 512) + 1];
        junk[0] = (byte)x;
        return (long)(((ulong)x * 0x9E3779B97F4A7C15UL) ^ (ulong)BitConverter.DoubleToInt64Bits(y * 2.0))
            + (junk[0] - (byte)x);
    }

    [UnmanagedCallersOnly]
    static long Cb(int native, long a, int b, double c, float d, long e, double f, long g, long h,
                   long i, long j, long k, long l, double m, double n, double o, double p, double q,
                   double r, double s)
    {
        Interlocked.Increment(ref callbacks);
        bool collect = native != 0
            && Interlocked.Increment(ref nativeCallbacks) % CallbacksPerCollection == 0;
        if (!seen) { seen = true; Interlocked.Increment(ref attached); }
        long[] ints = { a, b, e, g, h, i, j, k, l, 5 };
        ulong x = 0x84222325CBF29CE4UL;
        for (int z = 0; z < ints.Length; z++) x = (x ^ (ulong)ints[z]) * 0x9E3779B97F4A7C15UL + (ulong)z;
        double sum = c - f * 0.5 + m * 2.0 - n + o * 0.25 + p - q * 4.0 + r + s * 0.125;
        x ^= (ulong)BitConverter.DoubleToInt64Bits(sum)
            ^ ((ulong)BitConverter.SingleToUInt32Bits(d * 2.0f) << 5);

        // Live references across the nested call, and in some callbacks a
        // compacting collection: a rooted payload, a fresh array and a string.
        int idx = (int)((ulong)a % (ulong)Roots.Length);
        Payload root = Roots[idx];
        if ((a & 7) == 0) Interlocked.Exchange(ref Roots[idx], new Payload(idx));
        var tmp = new long[8 + (int)((ulong)e % 120)];
        for (int t = 0; t < tmp.Length; t++) tmp[t] = g ^ t;
        string str = "s" + (h & 0xffff).ToString("x");
        if (collect) Collect();
        long leaf = fz_clr_leaf((long)x, sum);
        bool ok = root.Intact(idx) && str == "s" + (h & 0xffff).ToString("x")
            && tmp.Length == 8 + (int)((ulong)e % 120);
        for (int t = 0; ok && t < tmp.Length; t++) ok = tmp[t] == (g ^ t);
        if (!ok) Interlocked.Increment(ref refBad);
        return (long)(x ^ (ulong)leaf);
    }

    public static void Run()
    {
        for (int i = 0; i < Roots.Length; i++) Roots[i] = new Payload(i);
        delegate* unmanaged<long, double, long> leaf2 = &Leaf2;
        fz_clr_set_leaf((IntPtr)leaf2);
        delegate* unmanaged<int, long, int, double, float, long, double, long, long, long, long,
                            long, long, double, double, double, double, double, double, double,
                            long> cb = &Cb;
        IntPtr cbp = (IntPtr)cb;
        ulong seed = Fz.Seed | 1;

        // Managed threads allocating throughout, one of them also doing the
        // compacting collections the callbacks ask for.
        bool stop = false;
        var collectors = new Thread[2];
        for (int t = 0; t < collectors.Length; t++)
        {
            int k = t;
            collectors[t] = new Thread(() =>
            {
                var keep = new List<byte[]>();
                for (int i = 0; !Volatile.Read(ref stop); i++)
                {
                    keep.Add(new byte[k == 0 ? 1000 + i % 5000 : 90_000]);
                    if (keep.Count > 64) keep.Clear();
                    if (k == 0 && collected < Volatile.Read(ref requested))
                    {
                        if (collected % 4 == 0)
                            GCSettings.LargeObjectHeapCompactionMode = GCLargeObjectHeapCompactionMode.CompactOnce;
                        GC.Collect(2, GCCollectionMode.Forced, true, true);
                        Volatile.Write(ref collected, collected + 1);
                    }
                    Thread.Yield();
                }
            });
            collectors[t].Start();
        }

        const int batches = 12;
        long mismatches = 0;
        ulong h = 0;
        int pthreads = 0;
        for (int b = 0; b < batches; b++)
        {
            int threads = 1 + b % 8, calls = 20 + b % 13;
            long s = (long)(seed * 0x2545F4914F6CDD1DUL) + b;
            long want = fz_clr_threads(cbp, threads, calls, s, 1, out long mm1);
            long got = fz_clr_threads(cbp, threads, calls, s, 0, out long mm2);
            pthreads += threads;
            mismatches += mm1 + mm2;
            if (got != want) Fz.Fail($"reversePInvoke batch {b}: threads {got:x16}, inline {want:x16}");
            h = Fz.Mix(h, (ulong)got);
        }
        // Several managed threads starting native batches at once.
        const int starterBatches = 2;
        var results = new long[3];
        var starters = new Thread[3];
        for (int t = 0; t < starters.Length; t++)
        {
            int k = t;
            starters[t] = new Thread(() =>
            {
                long acc = 0;
                for (int b = 0; b < starterBatches; b++)
                {
                    acc = acc * 31 + fz_clr_threads(cbp, 3, 10, (long)seed + k * 1000 + b, 0, out long mm);
                    Interlocked.Add(ref mismatches, mm);
                }
                results[k] = acc;
            });
            starters[t].Start();
        }
        foreach (var th in starters) th.Join();
        pthreads += starters.Length * starterBatches * 3;
        for (int t = 0; t < starters.Length; t++)
        {
            long acc = 0;
            for (int b = 0; b < starterBatches; b++)
                acc = acc * 31 + fz_clr_threads(cbp, 3, 10, (long)seed + t * 1000 + b, 1, out long mm);
            if (acc != results[t]) Fz.Fail($"reversePInvoke starter {t}: {results[t]:x16}, want {acc:x16}");
            h = Fz.Mix(h, (ulong)acc);
        }
        Volatile.Write(ref stop, true);
        foreach (var th in collectors) th.Join();
        if (mismatches != 0)
            Fz.Fail($"reversePInvoke: {mismatches} callback results differ from the native model");
        if (refBad != 0)
            Fz.Fail($"reversePInvoke: {refBad} callbacks saw a changed managed reference");
        for (int i = 0; i < Roots.Length; i++)
            if (!Roots[i].Intact(i)) Fz.Fail($"reversePInvoke: root {i} changed");
        Fz.Emit("batches", batches);
        Fz.Emit("result", h.ToString("x16"));
        Fz.Emit("callbacks", callbacks);
        Fz.Emit("nativeCallbacks", nativeCallbacks);
        Fz.Emit("leafCallbacks", leafCallbacks);
        Fz.Emit("pthreads", pthreads);
        Fz.Emit("attached", attached);
        Fz.Emit("collections2", GC.CollectionCount(2));
    }
}

/// One expected value: exact, or a floor where the count is a property of the
/// runtime's own scheduling rather than of the program.
readonly record struct Expect(string Exact, long Min)
{
    public static Expect Is(string value) => new(value, 0);
    public static Expect AtLeast(long min) => new(null, min);

    public string Judge(string got)
    {
        if (Exact != null) return got == Exact ? null : $"want {Exact}";
        if (!long.TryParse(got, out long n)) return $"want a number at least {Min}";
        return n >= Min ? null : $"want at least {Min}";
    }
}

sealed record Scenario(string Name, Action Run, (string Key, Expect Expect)[] Checks);

static class Driver
{
    static readonly Scenario[] Scenarios =
    {
        new("tier", Tier.Run, new[]
        {
            ("kernel", Expect.Is("cbc2ac2201591aef")),
            ("small", Expect.Is("817c5dbbe43e81b7")),
            ("threads", Expect.Is("996dc2b96b308fd2")),
            // What the runtime reported compiling, by optimization tier. A
            // method is first quick-jitted, then recompiled at tier 1 once call
            // counting finishes, and a loop already running is recompiled by
            // on-stack replacement. With DOTNET_TieredCompilation=0 the runtime
            // compiles everything at `Optimized` once and tier0, tier1 and osr
            // are all zero; with DOTNET_TC_OnStackReplacement=0 only osr is.
            // How many of them the background worker has promoted by the time
            // the scenario ends is a scheduling detail, so these are floors and
            // not exact counts.
            ("tier0", Expect.AtLeast(40)),
            ("tier1", Expect.AtLeast(20)),
            ("osr", Expect.AtLeast(2)),
            ("compiled", Expect.AtLeast(100)),
        }),
        new("gc", Gc.Run, new[]
        {
            ("mutate", Expect.Is("a35f42b3f5abdf4e")),
            ("finalized", Expect.Is("500")),
            ("weak_alive", Expect.Is("0")),
            // Collections per generation. The mutators force a precise number
            // of them, but how many more this thread gets through while they
            // run is a scheduling detail, so these are floors; both
            // architectures reached the low twenties.
            ("collections0", Expect.AtLeast(10)),
            ("collections1", Expect.AtLeast(10)),
            ("collections2", Expect.AtLeast(10)),
        }),
        new("reversePInvoke", ReversePInvoke.Run, new[]
        {
            ("batches", Expect.Is("12")),
            ("result", Expect.Is("851b86f210e4ae1e")),
            ("callbacks", Expect.Is("2736")),
            // Exactly half the callbacks arrived on pthreads this run created,
            // and the runtime attached every one of them plus the thread that
            // ran the inline halves.
            ("nativeCallbacks", Expect.Is("1368")),
            ("leafCallbacks", Expect.Is("686")),
            ("pthreads", Expect.Is("64")),
            ("attached", Expect.Is("65")),
            // One for every 32 callbacks on those threads, each of which waited
            // in its callback for it.
            ("collections2", Expect.AtLeast(42)),
        }),
    };

    // Judge compares one scenario's emitted lines with its checks. An absent
    // key is a failure, never a pass.
    static List<string> Judge(Scenario scenario, string output)
    {
        var emitted = new Dictionary<string, string>();
        foreach (var line in output.Split('\n'))
        {
            if (line.Length == 0) continue;
            int at = line.IndexOf(' ');
            if (at > 0) emitted[line[..at]] = line[(at + 1)..];
            Console.WriteLine($"clr.{scenario.Name} {line}");
        }
        var bad = new List<string>();
        foreach (var (key, expect) in scenario.Checks)
        {
            if (!emitted.TryGetValue(key, out string got)) bad.Add($"{key} absent");
            else
            {
                string why = expect.Judge(got);
                if (why != null) bad.Add($"{key} = {got}, {why}");
            }
        }
        return bad;
    }

    static int Drive()
    {
        int passed = 0, total = 0;
        var failed = new List<string>();
        foreach (var scenario in Scenarios)
        {
            var start = new ProcessStartInfo(Environment.ProcessPath)
            {
                RedirectStandardOutput = true,
                RedirectStandardError = true,
            };
            start.ArgumentList.Add("scenario");
            start.ArgumentList.Add(scenario.Name);
            using var child = Process.Start(start);
            string output = child.StandardOutput.ReadToEnd();
            string errors = child.StandardError.ReadToEnd();
            child.WaitForExit();
            var bad = Judge(scenario, output);
            if (child.ExitCode != 0) bad.Add($"child: status {child.ExitCode}, {errors.Trim()}");
            total += scenario.Checks.Length;
            if (bad.Count == 0)
            {
                passed++;
                Console.WriteLine($"SCENARIO clr.{scenario.Name}: PASS ({scenario.Checks.Length} checks)");
                continue;
            }
            failed.Add(scenario.Name);
            Console.WriteLine($"SCENARIO clr.{scenario.Name}: FAIL {string.Join("; ", bad)}");
        }
        if (failed.Count > 0)
        {
            Console.WriteLine($"RESULT fail clrruntime: {passed} of {Scenarios.Length} scenarios, "
                + $"{total} checks, failed {string.Join(",", failed)}");
            return 1;
        }
        Console.WriteLine($"RESULT pass clrruntime: {passed} of {Scenarios.Length} scenarios, {total} checks");
        return 0;
    }

    static int Main(string[] args)
    {
        if (args.Length == 0) return Drive();
        if (args.Length != 2 || args[0] != "scenario")
        {
            Console.WriteLine("FAIL usage: clrruntime | clrruntime scenario NAME");
            return 2;
        }
        var scenario = Scenarios.FirstOrDefault(s => s.Name == args[1]);
        if (scenario == null)
        {
            Console.WriteLine($"FAIL unknown scenario {args[1]}");
            return 2;
        }
        scenario.Run();
        return 0;
    }
}
