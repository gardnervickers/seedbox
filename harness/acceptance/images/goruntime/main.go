<<<<<<< HEAD
// Go runtime probes for the PV translator: asynchronous preemption
// (sysmon's SIGURG and the context it rewrites), goroutine stack growth,
// copying and shrinking, the concurrent collector's write barriers and
// finalizers, child processes started through Go's own clone/exec path,
// memory faults turned into recoverable panics, and callbacks from C
// threads (cgo.go).
||||||| 5b21c59f6
// Go runtime probes for the PV translator, ported from the retired DynamoRIO
// language corpus: asynchronous preemption (sysmon's SIGURG and the context it
// rewrites), goroutine stack growth, copying and shrinking, the concurrent
// collector's write barriers and finalizers, child processes started through
// Go's own clone/exec path, memory faults turned into recoverable panics, and
// callbacks from C threads (cgo.go).
=======
// Go runtime probes for the PV translator: asynchronous preemption (sysmon's SIGURG and the context it
// rewrites), goroutine stack growth, copying and shrinking, the concurrent
// collector's write barriers and finalizers, child processes started through
// Go's own clone/exec path, memory faults turned into recoverable panics, and
// callbacks from C threads (cgo.go).
>>>>>>> origin/fix/drop-test-headers
//
// There is no untranslated control run on the application path, so the image
// judges itself. The driver (no arguments) runs every scenario in its own
// child process and compares each emitted value with the expected value or
// activity floor in `scenarios`. Every concurrent result is also recomputed in
// one goroutine and must agree, so no expected value depends on scheduling,
// addresses or timing.
//
// Usage: goruntime | goruntime scenario NAME | goruntime exec-child ...
package main

import (
	"bufio"
	"errors"
	"fmt"
	"hash/fnv"
	"os"
	"os/exec"
	"os/signal"
	"runtime"
	"runtime/debug"
	"runtime/metrics"
	"sort"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"unsafe"
)

// One fixed seed keeps every expected value a property of this source. It is a
// variable, not a constant, so the scenarios can multiply it with wraparound.
var seed uint64 = 0x5eedb0a5c0ffee11

func emit(key string, v any) {
	fmt.Printf("%s %v\n", key, v)
}

func fail(format string, a ...any) {
	fmt.Printf("FAIL "+format+"\n", a...)
	os.Exit(1)
}

func xorshift(x uint64) uint64 {
	x ^= x << 13
	x ^= x >> 7
	x ^= x << 17
	return x
}

func hash64(v []uint64) string {
	h := fnv.New64a()
	for _, x := range v {
		h.Write([]byte(strconv.FormatUint(x, 16) + ","))
	}
	return fmt.Sprintf("%016x", h.Sum64())
}

func same(what string, got, want []uint64) {
	for i := range want {
		if got[i] != want[i] {
			fail("%s[%d] %x, want %x", what, i, got[i], want[i])
		}
	}
}

func metric(name string) uint64 {
	sample := []metrics.Sample{{Name: name}}
	metrics.Read(sample)
	if sample[0].Value.Kind() != metrics.KindUint64 {
		fail("metric %s is unavailable", name)
	}
	return sample[0].Value.Uint64()
}

var sink atomic.Uint64

// ---------------------------------------------------------------------------
// preempt

// work is a loop without calls, so only an asynchronous preemption stops it.
// Integer and floating-point state stays live in registers across every
// preemption. Each multiplication that feeds an addition is converted
// explicitly, which rounds it and so forbids the fused multiply-add an ARM64
// compiler would otherwise emit; the result is then the same on both
// architectures.
//
//go:noinline
func work(s uint64, n int) uint64 {
	x := s | 1
	f := float64(s%1000) + 0.5
	g := 1.0
	var acc uint64
	for i := 0; i < n; i++ {
		x ^= x << 13
		x ^= x >> 7
		x ^= x << 17
		f = float64(f*1.0000001) + float64(float64(x&0xff)*1e-3)
		if f > 1e6 {
			f -= 1e6
		}
		g = float64(g*0.999) + float64(f*1e-6)
		acc += x ^ uint64(int64(f*1024)) ^ uint64(int64(g*1e6))
	}
	return acc
}

// ring passes a token among n goroutines. Each spins without calls until the
// token is its own and then works without calls, so with one P every hand-off
// needs sysmon to preempt the holder asynchronously; the ring completing is
// the proof that it did.
func ring(n, rounds, iters int) []uint64 {
	var token atomic.Int64
	res := make([]uint64, n)
	var wg sync.WaitGroup
	for g := 0; g < n; g++ {
		wg.Add(1)
		go func(me int) {
			defer wg.Done()
			acc := seed + uint64(me)
			spin := uint64(1)
			for r := 0; r < rounds; r++ {
				for token.Load() != int64(r*n+me) {
					spin = spin*6364136223846793005 + 1442695040888963407
				}
				acc = work(acc, iters)
				token.Store(int64(r*n + me + 1))
			}
			res[me] = acc
			sink.Add(spin)
		}(g)
	}
	wg.Wait()
	return res
}

func ringWant(n, rounds, iters int) []uint64 {
	res := make([]uint64, n)
	for me := range res {
		acc := seed + uint64(me)
		for r := 0; r < rounds; r++ {
			acc = work(acc, iters)
		}
		res[me] = acc
	}
	return res
}

// spinners starts n goroutines that spin without calls until stop is set.
func spinners(n int, stop *atomic.Bool, wg *sync.WaitGroup) {
	var started atomic.Int64
	for i := 0; i < n; i++ {
		wg.Add(1)
		go func(i int) {
			defer wg.Done()
			started.Add(1)
			x := uint64(i + 1)
			for !stop.Load() {
				x = x*3 + 1
			}
			sink.Add(x)
		}(i)
	}
	for started.Load() < int64(n) {
		runtime.Gosched()
	}
}

// spinGC runs collections while goroutines spin without calls. Each
// collection's stop-the-world has to preempt the spinner holding the P
// asynchronously, so the number of forced cycles it completes counts
// preemptions the run could not have avoided.
func spinGC(spin, gcs int) uint64 {
	var stop atomic.Bool
	var wg sync.WaitGroup
	spinners(spin, &stop, &wg)
	before := metric("/gc/cycles/forced:gc-cycles")
	keep := make([][]byte, 0, gcs)
	for k := 0; k < gcs; k++ {
		keep = append(keep, make([]byte, 1<<20))
		runtime.GC()
		var ms runtime.MemStats
		runtime.ReadMemStats(&ms)
	}
	completed := metric("/gc/cycles/forced:gc-cycles") - before
	stop.Store(true)
	wg.Wait()
	sink.Add(uint64(len(keep)))
	return completed
}

// signals delivers SIGUSR1 to the process one at a time while goroutines spin
// without calls; the handler's goroutine only runs once one of them is
// preempted.
func signals(spin, count int) int {
	ch := make(chan os.Signal, 1)
	signal.Notify(ch, syscall.SIGUSR1)
	defer signal.Stop(ch)
	var stop atomic.Bool
	var wg sync.WaitGroup
	spinners(spin, &stop, &wg)
	got := 0
	for k := 0; k < count; k++ {
		if err := syscall.Kill(os.Getpid(), syscall.SIGUSR1); err != nil {
			fail("kill: %v", err)
		}
		<-ch
		got++
	}
	stop.Store(true)
	wg.Wait()
	return got
}

// sliced runs independent loops time-sliced on the available Ps.
func sliced(n, iters int) []uint64 {
	res := make([]uint64, n)
	var wg sync.WaitGroup
	for i := 0; i < n; i++ {
		wg.Add(1)
		go func(i int) {
			defer wg.Done()
			res[i] = work(seed+uint64(i)*7919, iters)
		}(i)
	}
	wg.Wait()
	return res
}

func preempt() {
	handoffs := 0
	for _, procs := range []int{1, 3} {
		runtime.GOMAXPROCS(procs)
		n, rounds, iters := 4, 2, 100_000
		got := ring(n, rounds, iters)
		same(fmt.Sprintf("ring.p%d", procs), got, ringWant(n, rounds, iters))
		emit(fmt.Sprintf("ring.p%d", procs), hash64(got))
		handoffs += n * rounds

		got = sliced(4, 250_000)
		want := make([]uint64, 4)
		for i := range want {
			want[i] = work(seed+uint64(i)*7919, 250_000)
		}
		same(fmt.Sprintf("sliced.p%d", procs), got, want)
		emit(fmt.Sprintf("sliced.p%d", procs), hash64(got))

		emit(fmt.Sprintf("spingc.p%d", procs), spinGC(3, 2))
		emit(fmt.Sprintf("signals.p%d", procs), signals(3, 4))
	}
	runtime.GOMAXPROCS(1)
	emit("ring.handoffs", handoffs)
}

// ---------------------------------------------------------------------------
// stack

// deep recurses with a 320-byte frame and passes a pointer into its caller's
// frame, so every stack copy must adjust it.
//
//go:noinline
func deep(n int, p *uint64, r uint64, bottom func()) uint64 {
	var local [40]uint64
	local[n%40] = r ^ *p
	local[(n+7)%40] = uint64(n)
	if n == 0 {
		bottom()
		return local[0] + *p
	}
	v := deep(n-1, &local[n%40], r*0x9E3779B97F4A7C15+uint64(n), bottom)
	return (v ^ local[n%40]) + local[(n+7)%40] + *p
}

var defers atomic.Int64

//go:noinline
func deepPanic(n int, r uint64) uint64 {
	var local [24]uint64
	local[n%24] = r
	defer func() { defers.Add(1) }()
	if n == 0 {
		panic(r)
	}
	return deepPanic(n-1, r*31+uint64(n)) + local[n%24]
}

func catch(n int, r uint64) (v uint64) {
	defer func() {
		if e := recover(); e != nil {
			v = e.(uint64)
		}
	}()
	return deepPanic(n, r)
}

func stack() {
	runtime.GOMAXPROCS(2)
	const G = 24
	x := seed | 1
	var all []uint64
	peak := uint64(0)
	for round := 0; round < 2; round++ {
		depths := make([]int, G)
		seeds := make([]uint64, G)
		for i := range depths {
			x = xorshift(x)
			depths[i] = 50 + int(x%750)
			seeds[i] = x
		}
		want := make([]uint64, G)
		for i := range want {
			base := uint64(i)
			want[i] = deep(depths[i], &base, seeds[i], func() {})
		}
		got := make([]uint64, G)
		var arrived, wg sync.WaitGroup
		arrived.Add(G)
		gate := make(chan struct{})
		var stop atomic.Bool
		var gcs sync.WaitGroup
		gcs.Add(1)
		go func() { // collections while the stacks grow
			defer gcs.Done()
			for !stop.Load() {
				runtime.GC()
				runtime.Gosched()
			}
		}()
		for i := 0; i < G; i++ {
			wg.Add(1)
			go func(i int) {
				defer wg.Done()
				base := uint64(i)
				got[i] = deep(depths[i], &base, seeds[i], func() { arrived.Done(); <-gate })
			}(i)
		}
		arrived.Wait() // every goroutine is at its deepest point
		if live := metric("/memory/classes/heap/stacks:bytes"); live > peak {
			peak = live
		}
		runtime.GC()
		close(gate)
		wg.Wait()
		stop.Store(true)
		gcs.Wait()
		runtime.GC() // shrinks the now idle stacks
		same(fmt.Sprintf("deep round %d", round), got, want)
		all = append(all, got...)
	}
	emit("deep", hash64(all))
	emit("stacks.peak.kib", peak/1024)

	var pv []uint64
	for i := 0; i < 200; i++ {
		x = xorshift(x)
		pv = append(pv, catch(int(x%400), x))
	}
	emit("panics", hash64(pv))
	emit("defers", defers.Load())

	// Goroutines that grow, block and grow again, each with a pointer into
	// its own stack.
	var wg sync.WaitGroup
	res := make([]uint64, 48)
	for i := range res {
		wg.Add(1)
		go func(i int) {
			defer wg.Done()
			var acc uint64
			base := uint64(i)
			for k := 0; k < 4; k++ {
				acc += deep(100+(i*37+k*101)%700, &base, uint64(i*k), runtime.Gosched)
			}
			res[i] = acc
		}(i)
	}
	wg.Wait()
	want := make([]uint64, len(res))
	for i := range want {
		base := uint64(i)
		for k := 0; k < 4; k++ {
			want[i] += deep(100+(i*37+k*101)%700, &base, uint64(i*k), func() {})
		}
	}
	same("regrow", res, want)
	emit("regrow", hash64(res))
}

// ---------------------------------------------------------------------------
// gc

type node struct {
	next *node
	val  uint64
	blob []byte
}

// mutate runs a seeded sequence of list operations. Every pointer store hits
// the write barrier while a collection is marking.
func mutate(s uint64, ops int) uint64 {
	const L = 64
	lists := make([]*node, L)
	index := make(map[uint64]*node)
	x := s | 1
	for i := 0; i < ops; i++ {
		x = xorshift(x)
		j, k := int(x%L), int((x>>8)%L)
		switch (x >> 16) % 8 {
		case 0, 1, 2: // push
			n := &node{next: lists[j], val: x}
			if (x>>24)%16 == 0 {
				n.blob = make([]byte, 1+int((x>>32)%40000))
				n.blob[0], n.blob[len(n.blob)-1] = byte(x), byte(x>>8)
			}
			lists[j] = n
			if (x>>28)%4 == 0 {
				index[x%4096] = n
			}
		case 3, 4: // move the head of list j to list k
			if n := lists[j]; n != nil {
				lists[j] = n.next
				n.next = lists[k]
				lists[k] = n
			}
		case 5: // drop the head
			if n := lists[j]; n != nil {
				lists[j] = n.next
			}
		case 6: // rewrite values in place
			for n := lists[j]; n != nil; n = n.next {
				n.val = n.val*31 + 7
			}
		case 7: // truncate at depth 8
			n := lists[j]
			for d := 0; n != nil && d < 8; d++ {
				n = n.next
			}
			if n != nil {
				n.next = nil
			}
		}
	}
	h := fnv.New64a()
	put := func(v uint64) { h.Write([]byte(strconv.FormatUint(v, 16) + ",")) }
	for _, l := range lists {
		for n := l; n != nil; n = n.next {
			put(n.val)
			if n.blob != nil {
				put(uint64(len(n.blob))<<16 | uint64(n.blob[0])<<8 | uint64(n.blob[len(n.blob)-1]))
			}
		}
		put(0)
	}
	keys := make([]uint64, 0, len(index))
	for k := range index {
		keys = append(keys, k)
	}
	sort.Slice(keys, func(a, b int) bool { return keys[a] < keys[b] })
	for _, k := range keys {
		put(k)
		put(index[k].val)
	}
	return h.Sum64()
}

type finalized struct {
	p   *int
	pad [4]uint64
}

//go:noinline
func garbage(n int, count *atomic.Int64) {
	for i := 0; i < n; i++ {
		v := i
		o := &finalized{p: &v}
		runtime.SetFinalizer(o, func(*finalized) { count.Add(1) })
	}
}

func gc() {
	runtime.GOMAXPROCS(2)
	debug.SetGCPercent(10)
	const W = 2
	const ops = 30_000
	want := make([]uint64, W)
	for i := range want {
		want[i] = mutate(seed+uint64(i), ops)
	}
	got := make([]uint64, W)
	var wg sync.WaitGroup
	for i := range got {
		wg.Add(1)
		go func(i int) {
			defer wg.Done()
			got[i] = mutate(seed+uint64(i), ops)
		}(i)
	}
	wg.Wait()
	same("mutate", got, want)
	emit("mutate", hash64(got))
	// The mutation above allocates enough, at a tenth of the default goal,
	// that the collector must have run on its own.
	emit("gc.automatic", metric("/gc/cycles/automatic:gc-cycles"))

	var count atomic.Int64
	const n = 500
	garbage(n, &count)
	for count.Load() < int64(n) {
		runtime.GC()
		runtime.Gosched()
	}
	emit("finalized", count.Load())
	emit("gc.forced", metric("/gc/cycles/forced:gc-cycles"))
	debug.SetGCPercent(100)
}

// ---------------------------------------------------------------------------
// exec

// Go's forkExec clones with CLONE_VFORK|CLONE_VM through its own raw syscall
// path, not libc's. The children are this executable again. Background
// goroutines allocate, collect and spin (so sysmon preempts them) throughout.

const execMark = "GORUNTIME_EXEC_MARK"

func self() string {
	if p, err := os.Executable(); err == nil {
		return p
	}
	return os.Args[0]
}

// execNoise allocates, collects and spins until stop is set.
func execNoise(stop *atomic.Bool, wg *sync.WaitGroup) {
	wg.Add(1)
	go func() {
		defer wg.Done()
		var keep [][]byte
		for i := 0; !stop.Load(); i++ {
			keep = append(keep, make([]byte, 32<<10))
			if len(keep) > 64 {
				keep = keep[:0]
			}
			if i%128 == 127 {
				runtime.GC()
			}
			runtime.Gosched()
		}
		sink.Add(uint64(len(keep)))
	}()
	spinners(2, stop, wg)
}

func childStatus(i int) int {
	return []int{0, 1, 2, 3, 42}[(seed+uint64(i)*7)%5]
}

// runRecord starts one child that writes "rec I" and exits with its chosen
// status.
func runRecord(i int) string {
	want := childStatus(i)
	cmd := exec.Command(self(), "exec-child", "rec", strconv.Itoa(i), strconv.Itoa(want))
	var stdout, stderr strings.Builder
	cmd.Stdout, cmd.Stderr = &stdout, &stderr
	if err := cmd.Start(); err != nil {
		fail("start rec %d: %v", i, err)
	}
	err := cmd.Wait()
	code := 0
	var ee *exec.ExitError
	if errors.As(err, &ee) {
		code = ee.ExitCode()
	} else if err != nil {
		fail("exec rec %d: %v", i, err)
	}
	if code != want {
		ps := cmd.ProcessState
		fail("rec %d exit %d, want %d (started pid %d, waited pid %d, status %#x, output %q, stderr %q)",
			i, code, want, cmd.Process.Pid, ps.Pid(),
			uint32(ps.Sys().(syscall.WaitStatus)), stdout.String(), stderr.String())
	}
	return stdout.String()
}

// records runs n record children from `workers` goroutines and checks every
// record once.
func records(n, workers int) string {
	got := make([]string, n)
	var next atomic.Int64
	var wg sync.WaitGroup
	for w := 0; w < workers; w++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for {
				i := int(next.Add(1) - 1)
				if i >= n {
					return
				}
				got[i] = runRecord(i)
			}
		}()
	}
	wg.Wait()
	h := fnv.New64a()
	for i, rec := range got {
		if rec != fmt.Sprintf("rec %d\n", i) {
			fail("record %d is %q", i, rec)
		}
		fmt.Fprintf(h, "%d:%d,", i, childStatus(i))
	}
	return fmt.Sprintf("%016x", h.Sum64())
}

// pacedSignals runs `children` children one at a time from a goroutine locked
// to its thread; each sends `per` SIGUSR1 to this process, waiting for an
// acknowledgement after each, so no two are ever pending together. Returns the
// number received.
func pacedSignals(usr1 chan os.Signal, children, per int) int {
	runtime.LockOSThread()
	defer runtime.UnlockOSThread()
	got := 0
	for c := 0; c < children; c++ {
		cmd := exec.Command(self(), "exec-child", "sig", strconv.Itoa(c), strconv.Itoa(per))
		stdin, err := cmd.StdinPipe()
		if err != nil {
			fail("stdin pipe: %v", err)
		}
		var stdout strings.Builder
		cmd.Stdout = &stdout
		if err := cmd.Start(); err != nil {
			fail("start sig child: %v", err)
		}
		for k := 0; k < per; k++ {
			<-usr1
			got++
			if _, err := stdin.Write([]byte{'a'}); err != nil {
				fail("ack: %v", err)
			}
		}
		stdin.Close()
		if err := cmd.Wait(); err != nil {
			fail("sig child %d: %v", c, err)
		}
		if want := fmt.Sprintf("sig %d %d\n", c, per); stdout.String() != want {
			fail("sig child %d printed %q", c, stdout.String())
		}
	}
	return got
}

func execProbe() {
	runtime.GOMAXPROCS(2)
	var stop atomic.Bool
	var wg sync.WaitGroup
	execNoise(&stop, &wg)

	// (a) Record children from two goroutines at once.
	const n = 8
	emit("exec.records", fmt.Sprintf("%d %s", n, records(n, 2)))

	// (b) The same with SIGCHLD and SIGUSR1 handled through os/signal, paced
	// SIGUSR1 from children started on a locked thread, and record children
	// running alongside.
	usr1 := make(chan os.Signal, 64)
	chld := make(chan os.Signal, 1024)
	signal.Notify(usr1, syscall.SIGUSR1)
	signal.Notify(chld, syscall.SIGCHLD)
	var side sync.WaitGroup
	side.Add(1)
	var sideHash string
	go func() {
		defer side.Done()
		sideHash = records(4, 2)
	}()
	children, per := 2, 3
	got := pacedSignals(usr1, children, per)
	side.Wait()
	signal.Stop(usr1)
	signal.Stop(chld)
	emit("exec.signals", fmt.Sprintf("%d of %d, extra %d", got, children*per, len(usr1)))
	emit("exec.sigchld", len(chld) > 0)
	emit("exec.side", sideHash)

	// (c) Children that set a marker and syscall.Exec this program again,
	// from the main goroutine or from a goroutine locked to another thread
	// while others run.
	h := fnv.New64a()
	const m = 3
	for i := 0; i < m; i++ {
		out, err := exec.Command(self(), "exec-child", "stage1", strconv.Itoa(i)).Output()
		code := 0
		var ee *exec.ExitError
		if errors.As(err, &ee) {
			code = ee.ExitCode()
		} else if err != nil {
			fail("stage1 %d: %v", i, err)
		}
		if want := fmt.Sprintf("exec %d m%d samepid\n", i, i); string(out) != want || code != i%4 {
			fail("stage1 %d printed %q exit %d", i, out, code)
		}
		fmt.Fprintf(h, "%s%d,", out, code)
	}
	emit("exec.reexec", fmt.Sprintf("%d %016x", m, h.Sum64()))

	stop.Store(true)
	wg.Wait()
	var ws syscall.WaitStatus
	pid, err := syscall.Wait4(-1, &ws, syscall.WNOHANG, nil)
	emit("exec.leaked", pid > 0 || !errors.Is(err, syscall.ECHILD))
}

// execChild is the child side: "rec I STATUS", "sig I COUNT", "stage1 I",
// "stage2 I PID".
func execChild(args []string) {
	if len(args) < 2 {
		os.Exit(100)
	}
	i, _ := strconv.Atoi(args[1])
	switch args[0] {
	case "rec":
		status, _ := strconv.Atoi(args[2])
		fmt.Printf("rec %d\n", i)
		os.Exit(status)
	case "sig":
		count, _ := strconv.Atoi(args[2])
		in := bufio.NewReader(os.Stdin)
		for k := 0; k < count; k++ {
			if err := syscall.Kill(os.Getppid(), syscall.SIGUSR1); err != nil {
				os.Exit(101)
			}
			if _, err := in.ReadByte(); err != nil {
				os.Exit(102)
			}
		}
		fmt.Printf("sig %d %d\n", i, count)
		os.Exit(0)
	case "stage1":
		runtime.GOMAXPROCS(2)
		var stop atomic.Bool
		var wg sync.WaitGroup
		execNoise(&stop, &wg)
		env := append(os.Environ(), fmt.Sprintf("%s=m%d", execMark, i))
		argv := []string{"goruntime", "exec-child", "stage2", strconv.Itoa(i), strconv.Itoa(os.Getpid())}
		run := func() {
			err := syscall.Exec(self(), argv, env)
			fmt.Printf("exec failed: %v\n", err)
			os.Exit(103)
		}
		if i%2 == 1 {
			go func() {
				runtime.LockOSThread()
				run()
			}()
			select {}
		}
		run()
	case "stage2":
		pid, _ := strconv.Atoi(args[2])
		same := "otherpid"
		if pid == os.Getpid() {
			same = "samepid"
		}
		fmt.Printf("exec %d %s %s\n", i, os.Getenv(execMark), same)
		os.Exit(i % 4)
	}
	os.Exit(104)
}

// ---------------------------------------------------------------------------
// faultRecovery

// With debug.SetPanicOnFault, a fault on a protected page becomes a
// runtime.Error panic carrying the fault address, raised from the signal frame
// the kernel (or a translator) built. Faults are taken through noinline loads
// and stores at several stack depths, on stacks that have just grown, with
// defers to run; each is recovered, access restored and the data checked, while
// other goroutines collect and spin so preemption and GC meet the faulting
// goroutines.

type addrError interface{ Addr() uintptr }

//go:noinline
func faultLoad(p *uint64) uint64 { return *p }

//go:noinline
func faultStore(p *uint64, v uint64) { *p = v }

var faultDefers atomic.Int64

// faultDeep recurses n frames of 256 bytes, then loads (or stores) through p.
//
//go:noinline
func faultDeep(n int, p *uint64, store bool, x uint64) uint64 {
	var local [32]uint64
	local[n%32] = x
	if n%5 == 0 {
		defer func() { faultDefers.Add(1) }()
	}
	if n == 0 {
		if store {
			faultStore(p, x)
			return x
		}
		return faultLoad(p) ^ local[0]
	}
	return faultDeep(n-1, p, store, x*31+uint64(n)) + local[n%32]
}

// tryFault returns the fault address (0 when no fault happened) and the value
// read.
func tryFault(n int, p *uint64, store bool, x uint64) (addr uintptr, v uint64) {
	defer func() {
		if e := recover(); e != nil {
			ae, ok := e.(addrError)
			if !ok {
				fail("fault panic %v is not an address error", e)
			}
			if _, ok := e.(runtime.Error); !ok {
				fail("fault panic %v is not a runtime.Error", e)
			}
			addr = ae.Addr()
		}
	}()
	return 0, faultDeep(n, p, store, x)
}

func faultWorker(id int, s uint64, rounds int) (uint64, int) {
	debug.SetPanicOnFault(true)
	runtime.LockOSThread()
	defer runtime.UnlockOSThread()
	pg := os.Getpagesize()
	const pages = 8
	mem, err := syscall.Mmap(-1, 0, pages*pg, syscall.PROT_READ|syscall.PROT_WRITE,
		syscall.MAP_ANON|syscall.MAP_PRIVATE)
	if err != nil {
		fail("mmap: %v", err)
	}
	defer syscall.Munmap(mem)
	words := pages * pg / 8
	word := func(i int) *uint64 { return (*uint64)(unsafe.Pointer(&mem[i*8])) }
	x := s | 1
	for i := 0; i < words; i++ {
		x = xorshift(x)
		*word(i) = x
	}
	model := make([]uint64, words)
	for i := range model {
		model[i] = *word(i)
	}
	h := fnv.New64a()
	faults := 0
	for r := 0; r < rounds; r++ {
		x = xorshift(x)
		page := int(x % pages)
		i := page*(pg/8) + int((x>>8)%uint64(pg/8))
		depth := []int{0, 1, 7, 60, 300}[(x>>20)%5]
		store := (x>>24)%3 == 0
		prot := syscall.PROT_NONE
		if store && (x>>26)%2 == 0 {
			prot = syscall.PROT_READ // a store to a read-only page faults too
		}
		pageMem := mem[page*pg : (page+1)*pg]
		if err := syscall.Mprotect(pageMem, prot); err != nil {
			fail("mprotect: %v", err)
		}
		addr, _ := tryFault(depth, word(i), store, x)
		if err := syscall.Mprotect(pageMem, syscall.PROT_READ|syscall.PROT_WRITE); err != nil {
			fail("mprotect: %v", err)
		}
		if addr != uintptr(unsafe.Pointer(word(i))) {
			fail("fault %d.%d at %#x, want %#x", id, r, addr, uintptr(unsafe.Pointer(word(i))))
		}
		faults++
		// The page still holds the model; an unprotected access now succeeds.
		if a, v := tryFault(0, word(i), false, x); a != 0 || v != model[i]^x {
			fail("load after restore %d.%d: fault %#x, value %x", id, r, a, v)
		}
		if *word(i) != model[i] {
			fail("word %d changed by a faulting store: %x, want %x", i, *word(i), model[i])
		}
		fmt.Fprintf(h, "%d:%d:%t,", i, depth, store)
	}
	for i := range model {
		if *word(i) != model[i] {
			fail("word %d: %x, want %x", i, *word(i), model[i])
		}
	}
	return h.Sum64(), faults
}

func faultRecovery() {
	runtime.GOMAXPROCS(2)
	var stop atomic.Bool
	var wg sync.WaitGroup
	execNoise(&stop, &wg)
	const W = 2
	const rounds = 60
	hs := make([]uint64, W)
	counts := make([]int, W)
	var fw sync.WaitGroup
	for w := 0; w < W; w++ {
		fw.Add(1)
		go func(w int) {
			defer fw.Done()
			hs[w], counts[w] = faultWorker(w, seed+uint64(w)*0x9E37, rounds)
		}(w)
	}
	fw.Wait()
	stop.Store(true)
	wg.Wait()
	total := 0
	for _, c := range counts {
		total += c
	}
	emit("fault.recovered", fmt.Sprintf("%d of %d", total, W*rounds))
	emit("fault.shapes", hash64(hs))
	emit("fault.defers", faultDefers.Load())
}

// ---------------------------------------------------------------------------
// driver

// check is one judgement on an emitted key: an exact value, or a decimal floor
// that a run which stopped exercising the runtime cannot reach.
type check struct {
	key   string
	floor bool
	want  string
}

func exact(key, want string) check { return check{key: key, want: want} }
func atLeast(key string, want int64) check {
	return check{key: key, floor: true, want: strconv.FormatInt(want, 10)}
}

var scenarios = []struct {
	name   string
	run    func()
	checks []check
}{
	{"preempt", preempt, []check{
		exact("ring.p1", "646642c32f9a2323"),
		exact("sliced.p1", "7222adcd97bb7f83"),
		// Each collection stopped three goroutines spinning without calls.
		exact("spingc.p1", "2"),
		// Each signal reached its handler's goroutine past the same spinners.
		exact("signals.p1", "4"),
		exact("ring.p3", "646642c32f9a2323"),
		exact("sliced.p3", "7222adcd97bb7f83"),
		exact("spingc.p3", "2"),
		exact("signals.p3", "4"),
		// The token went round a ring of call-free loops at one P, which only
		// asynchronous preemption can advance.
		exact("ring.handoffs", "16"),
	}},
	{"stack", stack, []check{
		exact("deep", "f3a0aa2130212763"),
		exact("panics", "d7259c5b1dfc97b7"),
		exact("defers", "42828"),
		exact("regrow", "1df5f78cb9ffb1bb"),
		// 24 goroutines parked at their deepest point hold far more stack
		// than the 8 KiB each starts with.
		atLeast("stacks.peak.kib", 2048),
	}},
	{"gc", gc, []check{
		exact("mutate", "3a6c7a7cdcd5036c"),
		exact("finalized", "500"),
		atLeast("gc.automatic", 3),
		atLeast("gc.forced", 1),
	}},
	{"exec", execProbe, []check{
		exact("exec.records", "8 5552169674b3a73d"),
		exact("exec.signals", "6 of 6, extra 0"),
		exact("exec.sigchld", "true"),
		exact("exec.side", "6c02b2a95af66e5f"),
		exact("exec.reexec", "3 27a47f25b616500d"),
		exact("exec.leaked", "false"),
	}},
	{"faultRecovery", faultRecovery, []check{
		exact("fault.recovered", "120 of 120"),
		exact("fault.shapes", "8f4865aea85b845a"),
		exact("fault.defers", "2274"),
	}},
	{"cgoThreads", cgoThreads, []check{
		exact("cgo.batches", "6 24c6eec88c2e7f58"),
		exact("cgo.goroutines", "3ef46026c805c431"),
		exact("cgo.callbacks", "324"),
		exact("cgo.leaves", "36"),
		// Each batch's callbacks arrived on exactly the pthreads C created.
		exact("cgo.threads", "27"),
	}},
}

// judge compares one scenario's emitted lines with its checks. An absent or
// unparsable key is a failure, never a pass.
func judge(name string, checks []check, out string) []string {
	emitted := map[string]string{}
	for _, line := range strings.Split(out, "\n") {
		if line == "" {
			continue
		}
		if key, value, ok := strings.Cut(line, " "); ok {
			emitted[key] = value
		}
		fmt.Printf("go.%s %s\n", name, line)
	}
	var bad []string
	for _, c := range checks {
		got, ok := emitted[c.key]
		switch {
		case !ok:
			bad = append(bad, fmt.Sprintf("%s absent", c.key))
		case !c.floor && got != c.want:
			bad = append(bad, fmt.Sprintf("%s = %s, want %s", c.key, got, c.want))
		case c.floor:
			value, err := strconv.ParseInt(got, 10, 64)
			want, _ := strconv.ParseInt(c.want, 10, 64)
			if err != nil || value < want {
				bad = append(bad, fmt.Sprintf("%s = %s, want at least %s", c.key, got, c.want))
			}
		}
	}
	return bad
}

func drive() int {
	passed, total := 0, 0
	var failed []string
	for _, s := range scenarios {
		out, err := exec.Command(self(), "scenario", s.name).Output()
		bad := judge(s.name, s.checks, string(out))
		if err != nil {
			stderr := ""
			var ee *exec.ExitError
			if errors.As(err, &ee) {
				stderr = strings.TrimSpace(string(ee.Stderr))
			}
			bad = append(bad, fmt.Sprintf("child: %v %s", err, stderr))
		}
		total += len(s.checks)
		if len(bad) == 0 {
			passed++
			fmt.Printf("SCENARIO go.%s: PASS (%d checks)\n", s.name, len(s.checks))
			continue
		}
		failed = append(failed, s.name)
		fmt.Printf("SCENARIO go.%s: FAIL %s\n", s.name, strings.Join(bad, "; "))
	}
	if len(failed) > 0 {
		fmt.Printf("RESULT fail goruntime: %d of %d scenarios, %d checks, failed %s\n",
			passed, len(scenarios), total, strings.Join(failed, ","))
		return 1
	}
	fmt.Printf("RESULT pass goruntime: %d of %d scenarios, %d checks\n",
		passed, len(scenarios), total)
	return 0
}

func main() {
	if len(os.Args) > 2 && os.Args[1] == "exec-child" {
		execChild(os.Args[2:])
	}
	if len(os.Args) == 1 {
		os.Exit(drive())
	}
	if len(os.Args) != 3 || os.Args[1] != "scenario" {
		fail("usage: goruntime | goruntime scenario NAME")
	}
	for _, s := range scenarios {
		if s.name == os.Args[2] {
			s.run()
			return
		}
	}
	fail("unknown scenario %s", os.Args[2])
}
