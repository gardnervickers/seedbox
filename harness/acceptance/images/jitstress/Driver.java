/* **********************************************************
 * Copyright (c) 2026 Google, Inc.  All rights reserved.
 * **********************************************************/

/*
 * Redistribution and use in source and binary forms, with or without
 * modification, are permitted provided that the following conditions are met:
 *
 * * Redistributions of source code must retain the above copyright notice,
 *   this list of conditions and the following disclaimer.
 *
 * * Redistributions in binary form must reproduce the above copyright notice,
 *   this list of conditions and the following disclaimer in the documentation
 *   and/or other materials provided with the distribution.
 *
 * * Neither the name of Google, Inc. nor the names of its contributors may be
 *   used to endorse or promote products derived from this software without
 *   specific prior written permission.
 *
 * THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
 * AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
 * IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE
 * ARE DISCLAIMED. IN NO EVENT SHALL GOOGLE, INC. OR CONTRIBUTORS BE LIABLE
 * FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
 * DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR
 * SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER
 * CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT
 * LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY
 * OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH
 * DAMAGE.
 */

/*
 * Provenance: the JVM flags, the scenario definitions, the -Xlog selection and
 * the log counting below are ported from the retired DynamoRIO fixture suite's
 * dynamorio/translator/jvm/source_oracle.py (sha256
 * c64503475224dbb244a0ee8e0b847f6fe7939cf285e4d408fcb6946f46606399), itself
 * extracted from DynamoRIO commit 356c1821045a4b5678d0813e132074324623df6e
 * suite/tests/jvm/jitstress.py, whose notice is above and must travel with this
 * file.  The upstream runner, its build and campaign machinery, its DynamoRIO
 * phases and its Python are not ported; the floors are recalibrated for the
 * guest and the sizes it can afford (see FLOORS and SCENARIOS).
 */

import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.TreeSet;
import java.util.regex.Matcher;
import java.util.regex.Pattern;
import java.util.stream.Stream;

/**
 * Self-checking HotSpot JIT stress for the PV translator.
 *
 * <p>There is no untranslated control run on the application path: every
 * process in the guest, HotSpot and the code it emits included, runs under the
 * translator.  So the image judges itself.  For each scenario the driver runs
 * JitStress three times in its own child JVM -- twice with the default tiered
 * compilers and once with {@code -Xint} -- and requires all three to print the
 * one RESULT line this source expects, with {@code mismatches=0}.  Interpreter
 * against C1/C2 is a real differential oracle for JIT-emitted code under
 * translation: every value that enters a checksum is a model computed in
 * JitStress itself, independent of scheduling and of which code ran.
 *
 * <p>Agreement alone would pass a run whose compilers never fired, so each JIT
 * run's {@code -Xlog} output is counted and compared with the scenario's
 * floors; a run below them is INSUFFICIENT_STRESS, which is a failure.  The
 * {@code -Xint} run is held to the opposite: it must compile nothing.
 *
 * <p>Usage: {@code java -cp /jitstress.jar Driver [scenario...]}, the whole
 * set when no scenario is named.  Output is one
 * {@code SCENARIO jvm.<name>: PASS (N checks)} or {@code FAIL <reasons>} line
 * per scenario and a final {@code RESULT pass|fail jitstress: ...}; the exit
 * status is 0 only when every scenario passed.
 */
public final class Driver {
    /** Fixed: every expected RESULT line is a property of (seed, ops, threads). */
    private static final long SEED = 1;

    private static final Path JAR = Path.of("/jitstress.jar");
    private static final String JAVA = System.getProperty("java.home") + "/bin/java";

    /** Fixed ergonomics (GC, compiler threads) whatever the CPU set. */
    private static final List<String> BASE = List.of(
            "-Xmx384m", "-Xss1m", "-XX:-UsePerfData", "-XX:-CreateCoredumpOnCrash",
            "-XX:ActiveProcessorCount=2");

    /** Unlimited traps: every trap deoptimizes and recompiles ("deoptstorm"). */
    private static final List<String> DEOPTSTORM = List.of(
            "-XX:PerBytecodeTrapLimit=1000000", "-XX:PerMethodTrapLimit=1000000",
            "-XX:PerMethodRecompilationCutoff=-1", "-XX:PerBytecodeRecompilationCutoff=-1");

    private static final String XLOG =
            "-Xlog:jit+compilation=debug,deoptimization=debug,exceptions=info,"
            + "codecache=info,class+unload=info,redefine+class=info"
            + ":file=%s:uptime,tid,level,tags:filecount=0";

    /** The two tiered runs come first; -Xint must agree with both. */
    private static final List<String> MODES = List.of("jit1", "jit2", "xint");

    /** At most this many lines of a child's stderr or hs_err file are echoed. */
    private static final int EVIDENCE_LINES = 40;

    private record Scenario(String name, int threads, long ops, List<String> flags,
                            String c2Target, String result, Map<String, Long> floors) {}

    /**
     * Floors: counts a compiled run must reach, or the scenario is
     * INSUFFICIENT_STRESS, which is a failure and not a pass.
     *
     * <p>Calibrated by running this image in the guest on ARM64 (JDK 25.0.5,
     * ActiveProcessorCount=2) at the sizes below, taking the smallest count
     * each key reached and halving it, with a wider margin where the spread
     * between runs was wide.  Every floor also holds for a host run of the same
     * image, so a count below one is a statement about this workload and not
     * about where it ran.  Within one simulation seed the guest is
     * deterministic and these counts repeat exactly; between seeds the guest's
     * scheduling moves, and that is what the margin is for.  A host far slower
     * than either -- the same image under qemu emulation, for one -- leaves the
     * compilers so far behind the application that DeoptCycle's trap bursts
     * land in interpreted code and its deopts floor is rightly unmet; that is
     * the floors working, not a number to lower.
     *
     * <p>Two of the original suite's floors are not here.  Its
     * npe_through_icsite counted NPEs that C2's runtime handler dispatched from
     * the compiled site; in the guest that count is reliably zero, because C2
     * leaves the site's implicit null check as an uncommon trap and never
     * recompiles it to throw directly, so each null receiver deoptimizes
     * instead (deopts rises from about 30 to about 16,000 and the exception is
     * dispatched one frame up, in the worker).  The results are unchanged -- it
     * is a compilation-policy difference, not a semantic one -- so npe_created,
     * which the -OmitStackTraceInFastThrow flag below makes exact, takes its
     * place and npe_through_icsite stays in the reported counts.  Its
     * execution_samples floor asked for one JFR execution sample per compiled
     * run; the compiled runs finish in tens of milliseconds of simulated time,
     * which a sampler with a 1 ms period cannot reliably populate (the
     * interpreted run, far longer in simulated time, collects dozens).  JFR
     * itself stays on the scenario's critical path: the recording is started,
     * stopped, dumped and read back before the RESULT line exists.
     */
    private static Map<String, Long> atLeast(Object... pairs) {
        Map<String, Long> floors = new LinkedHashMap<>();
        for (int i = 0; i < pairs.length; i += 2) {
            floors.put((String) pairs[i], ((Number) pairs[i + 1]).longValue());
        }
        return floors;
    }

    /**
     * The four scenarios, their JVM flags and their one expected RESULT line.
     *
     * <p>The sizes are the original suite's, because the floors need them: at a
     * quarter of IcNull's operations HotSpot often never reaches C2 on an
     * inline-cache site at all, and a scenario that cannot reliably reach the
     * state it is testing is worth nothing.  Shrinking them also saves little,
     * twelve JVM startups being most of the cost of a small run.  What was cut
     * instead is the original's seven cases (four of them the same scenarios at
     * a second seed or operation count) and its fourth, DynamoRIO-instrumented
     * mode.  A checksum is a property of (scenario, seed, ops, threads), so
     * changing a size changes the expected line below.
     */
    private static final List<Scenario> SCENARIOS = List.of(
            // Inline-cache transitions with null receivers faulting at the
            // callee's entry: C2 leaves the receiver null check implicit, so
            // every null receiver is a SIGSEGV inside JIT-emitted code.
            new Scenario("IcNull", 4, 100_000,
                    List.of("-XX:CompileCommand=quiet",
                            "-XX:CompileCommand=dontinline,*::icsite",
                            "-XX:CompileCommand=dontinline,*::f",
                            // No receiver or argument profiles: C2 keeps a real
                            // virtual call and does not speculate on the receiver.
                            "-XX:TypeProfileWidth=0", "-XX:TypeProfileLevel=0",
                            // Keep every null receiver on the runtime's throw
                            // path. Without this HotSpot recompiles a site that
                            // has thrown often to raise a preallocated
                            // exception instead, and whether it does so before
                            // the nulls stop is a coin flip, which would leave
                            // the floor below meaning nothing.
                            "-XX:-OmitStackTraceInFastThrow",
                            "-XX:CompileThresholdScaling=0.05"),
                    "JitStress\\$S\\d::icsite",
                    "RESULT v1 scenario=IcNull seed=1 ops=100000 expectedExceptions=20162"
                            + " mismatches=0 checksum=3049d02cdca4cb12",
                    atLeast("compiles", 500, "c2_icsites", 8, "npe_created", 10_000,
                            "class_unloads", 8, "made_not_entrant", 80)),
            // Uncommon traps whose outcome flips in bursts, with the values
            // deopt must rematerialize in every result.  The original floored
            // C2 compiles of dc1-3 specifically; whether C2 ever gets to them
            // before the next trap storm turns out to be a coin flip even at
            // the original size, and the original absorbed that by rerunning
            // the case at another seed, which a workload with one seed per run
            // cannot do.  c2_compiles with deopts and made_not_entrant says the
            // same thing without the flake: C2 ran, compiled code trapped, and
            // methods were thrown away and recompiled.
            new Scenario("DeoptCycle", 3, 40_000,
                    concat(DEOPTSTORM, List.of("-XX:-OmitStackTraceInFastThrow",
                            "-XX:CompileThresholdScaling=0.05")),
                    "JitStress\\$DeoptCycle::dc[123]",
                    "RESULT v1 scenario=DeoptCycle seed=1 ops=40000 expectedExceptions=1797"
                            + " mismatches=0 checksum=5ab0985d82db7c20",
                    atLeast("compiles", 400, "deopts", 150, "made_not_entrant", 60,
                            "c2_compiles", 20)),
            // JFR execution sampling suspends threads at arbitrary JIT pcs
            // while they take implicit null checks, under ZGC.
            new Scenario("JfrNpe", 3, 300_000, List.of("-XX:+UseZGC"),
                    "JitStress\\$JfrNpe::step",
                    "RESULT v1 scenario=JfrNpe seed=1 ops=300000 expectedExceptions=112500"
                            + " mismatches=0 checksum=4824bc3f40a9b569",
                    atLeast("compiles", 500, "c2_target", 1, "made_not_entrant", 60)),
            // Redefinition under a hot compiled caller: obsolete frames must
            // finish in their own version, later calls must see the new one.
            new Scenario("Redefine", 1, 20, List.of(),
                    "JitStressRTarget::capture",
                    "RESULT v1 scenario=Redefine seed=1 ops=20 expectedExceptions=0"
                            + " mismatches=0 checksum=8dd4e1278de9bd30",
                    atLeast("compiles", 200, "c2_target", 10, "made_not_entrant", 50,
                            "redefinitions", 40)));

    private static List<String> concat(List<String> a, List<String> b) {
        List<String> all = new ArrayList<>(a);
        all.addAll(b);
        return all;
    }

    private record Child(int status, String stdout, String stderr, List<Path> errorFiles) {}

    public static void main(String[] args) throws Exception {
        List<Scenario> selected = new ArrayList<>();
        for (String name : args) {
            SCENARIOS.stream().filter(scenario -> scenario.name().equals(name)).findFirst()
                    .ifPresentOrElse(selected::add, () -> {
                        System.out.println("usage: java -cp /jitstress.jar Driver [scenario...]");
                        System.exit(2);
                    });
        }
        if (selected.isEmpty()) {
            selected.addAll(SCENARIOS);
        }
        // A fixed path, so the flags echoed below are the same bytes every run.
        Path base = Files.createDirectories(Path.of("/tmp/jitstress"));
        int passed = 0;
        int checks = 0;
        List<String> failed = new ArrayList<>();
        for (Scenario scenario : selected) {
            List<String> problems = new ArrayList<>();
            int count = scenario(scenario, base, problems);
            checks += count;
            if (problems.isEmpty()) {
                passed++;
                System.out.println("SCENARIO jvm." + scenario.name() + ": PASS (" + count
                                   + " checks)");
            } else {
                failed.add(scenario.name());
                System.out.println("SCENARIO jvm." + scenario.name() + ": FAIL "
                                   + String.join("; ", problems));
            }
            System.out.flush();
        }
        String tail = passed + " of " + selected.size() + " scenarios, " + checks + " checks";
        if (failed.isEmpty()) {
            System.out.println("RESULT pass jitstress: " + tail);
        } else {
            System.out.println("RESULT fail jitstress: " + tail + ", failed "
                               + String.join(",", failed));
        }
        System.out.flush();
        System.exit(failed.isEmpty() ? 0 : 1);
    }

    /** Runs one scenario's three modes; returns the number of checks made. */
    private static int scenario(Scenario scenario, Path base, List<String> problems)
            throws IOException, InterruptedException {
        int checks = 0;
        List<String> results = new ArrayList<>();
        for (String mode : MODES) {
            String tag = "jvm." + scenario.name() + "." + mode;
            int before = problems.size();
            Path directory = Files.createDirectories(base.resolve(scenario.name() + "-" + mode));
            Path log = directory.resolve("jvm.log");
            List<String> command = command(scenario, mode, directory, log);
            System.out.println(tag + " run " + String.join(" ", command));
            System.out.flush();
            long started = System.nanoTime();
            Child child = exec(command, directory);
            long elapsed = (System.nanoTime() - started) / 1_000_000;
            String result = null;
            for (String line : child.stdout().split("\n", -1)) {
                if (line.isEmpty()) {
                    continue;
                }
                System.out.println(tag + " " + line);
                if (line.startsWith("RESULT ")) {
                    result = line;
                }
            }
            Map<String, Long> counts = counts(log, child.stdout(), scenario.c2Target());
            // Guest time, reported and never asserted on: it says which
            // scenario costs what when the sizes are next revisited.
            System.out.println(tag + " guestMs " + elapsed);
            System.out.println(tag + " counts " + render(counts));

            // The RESULT line itself: exact, including the checksum, which is a
            // property of this source and not of the tier that produced it.
            checks++;
            if (result == null) {
                problems.add(mode + ".result absent");
            } else {
                results.add(result);
                if (!result.equals(scenario.result())) {
                    problems.add(mode + ".result = " + result + ", want " + scenario.result());
                }
            }
            if (child.status() != 0) {
                problems.add(mode + ": exit status " + child.status());
            }
            for (Path error : child.errorFiles()) {
                problems.add(mode + ": " + error.getFileName() + " written");
            }
            if (mode.startsWith("jit")) {
                System.out.println(tag + " floors " + render(scenario.floors()));
                checks += floors(scenario, mode, counts, problems);
            } else {
                // An interpreted run compiles no Java method at any tier (it
                // still generates the two Continuation native wrappers, which
                // carry no tier). This is what makes a "JIT" run that silently
                // lost its compilers impossible to pass.
                checks++;
                long tiered = counts.get("tiered_compiles");
                if (tiered != 0) {
                    problems.add(mode + ".tiered_compiles = " + tiered + ", want 0");
                }
            }
            if (problems.size() != before) {
                evidence(tag, child, log);
            }
        }
        // The named oracle: the tiered runs and the interpreted run agree.
        checks++;
        if (results.size() != MODES.size() || new TreeSet<>(results).size() != 1) {
            problems.add("modes.agree: " + results);
        }
        return checks;
    }

    /** Compares one JIT run's counts with the scenario's floors. */
    private static int floors(Scenario scenario, String mode, Map<String, Long> counts,
                              List<String> problems) {
        List<String> below = new ArrayList<>();
        for (Map.Entry<String, Long> floor : scenario.floors().entrySet()) {
            long got = counts.getOrDefault(floor.getKey(), -1L);
            if (got < floor.getValue()) {
                below.add(floor.getKey() + " = " + got + ", floor " + floor.getValue());
            }
        }
        if (!below.isEmpty()) {
            problems.add(mode + " INSUFFICIENT_STRESS: " + String.join(", ", below));
        }
        return scenario.floors().size();
    }

    private static List<String> command(Scenario scenario, String mode, Path directory, Path log) {
        List<String> command = new ArrayList<>();
        command.add(JAVA);
        command.addAll(BASE);
        command.addAll(scenario.flags());
        if (mode.equals("xint")) {
            command.add("-Xint");
        }
        command.add("-XX:ErrorFile=" + directory.resolve("hs_err_%p.log"));
        command.add(String.format(Locale.ROOT, XLOG, log));
        command.add("-javaagent:" + JAR);
        command.add("-Djava.io.tmpdir=" + directory);
        command.add("-Dscenario=" + scenario.name());
        command.add("-Dseed=" + SEED);
        command.add("-Dops=" + scenario.ops());
        command.add("-Dthreads=" + scenario.threads());
        command.add("-cp");
        command.add(JAR.toString());
        command.add("JitStress");
        return command;
    }

    private static Child exec(List<String> command, Path directory)
            throws IOException, InterruptedException {
        Path out = directory.resolve("stdout.txt");
        Path err = directory.resolve("stderr.txt");
        Process process = new ProcessBuilder(command)
                .directory(directory.toFile())
                .redirectOutput(out.toFile())
                .redirectError(err.toFile())
                .start();
        int status = process.waitFor();
        List<Path> errorFiles = new ArrayList<>();
        try (Stream<Path> entries = Files.list(directory)) {
            entries.filter(path -> path.getFileName().toString().startsWith("hs_err"))
                    .sorted()
                    .forEach(errorFiles::add);
        }
        return new Child(status, read(out), read(err), errorFiles);
    }

    private static String read(Path path) throws IOException {
        return Files.exists(path) ? Files.readString(path, StandardCharsets.UTF_8) : "";
    }

    /**
     * Echoes a failing child's stderr, any HotSpot error file, what the log
     * says happened to the scenario's own methods -- which is what tells a
     * floor that went unmet apart from one met by another path -- and the
     * log's tail.
     */
    private static void evidence(String tag, Child child, Path log) throws IOException {
        for (String line : head(child.stderr(), EVIDENCE_LINES)) {
            System.out.println(tag + " stderr " + line);
        }
        for (Path error : child.errorFiles()) {
            for (String line : head(read(error), EVIDENCE_LINES)) {
                System.out.println(tag + " " + error.getFileName() + " " + line);
            }
        }
        if (Files.exists(log)) {
            List<String> lines = head(read(log), Integer.MAX_VALUE);
            int exceptions = 0;
            int deoptimizations = 0;
            for (String line : lines) {
                if (!line.contains("JitStress")) {
                    continue;
                }
                if (line.contains("[exceptions") && exceptions < EVIDENCE_LINES / 8) {
                    exceptions++;
                } else if (line.contains("[deoptimization")
                        && deoptimizations < EVIDENCE_LINES / 2) {
                    deoptimizations++;
                } else {
                    continue;
                }
                System.out.println(tag + " subject " + line);
            }
            for (String line : lines.subList(Math.max(0, lines.size() - EVIDENCE_LINES),
                                             lines.size())) {
                System.out.println(tag + " jvm.log " + line);
            }
        }
        System.out.flush();
    }

    private static List<String> head(String text, int limit) {
        List<String> lines = new ArrayList<>();
        for (String line : text.split("\n", -1)) {
            if (!line.isEmpty() && lines.size() < limit) {
                lines.add(line);
            }
        }
        return lines;
    }

    private static String render(Map<String, Long> counts) {
        StringBuilder rendered = new StringBuilder();
        for (Map.Entry<String, Long> count : counts.entrySet()) {
            rendered.append(rendered.isEmpty() ? "" : " ")
                    .append(count.getKey()).append('=').append(count.getValue());
        }
        return rendered.toString();
    }

    // "<id> <flags> <level> <method> (<size> bytes)"
    private static final Pattern COMPILE = Pattern.compile("\\d+\\s+[%sbn!]*\\s*(\\d)\\s+(\\S+)");
    private static final Pattern IC_SITE = Pattern.compile("JitStress\\$(S\\d)::icsite");
    private static final Pattern EXCEPTION_AT = Pattern.compile("Exception <a [^>]*> \\(0x");

    /** Counts completed events (not requests) in the -Xlog file. */
    private static Map<String, Long> counts(Path log, String stdout, String c2Target)
            throws IOException {
        Map<String, Long> counts = new LinkedHashMap<>();
        for (String key : List.of("compiles", "tiered_compiles", "c2_compiles", "c2_target",
                                  "c2_icsites", "made_not_entrant", "deopts", "npe_created",
                                  "npe_through_icsite", "compiled_exceptions", "class_unloads",
                                  "redefinitions", "execution_samples")) {
            counts.put(key, 0L);
        }
        Pattern target = Pattern.compile(c2Target);
        TreeSet<String> icSites = new TreeSet<>();
        if (Files.exists(log)) {
            for (String line : Files.readAllLines(log, StandardCharsets.UTF_8)) {
                // "[uptime][tid][level][tags   ] message"
                int end = line.indexOf("] ");
                if (end < 0) {
                    continue;
                }
                String tags = line.substring(0, end);
                String message = line.substring(end + 2).trim();
                if (tags.contains("[jit,compilation")) {
                    if (message.contains("made not entrant")) {
                        bump(counts, "made_not_entrant");
                        continue;
                    }
                    bump(counts, "compiles");
                    Matcher compile = COMPILE.matcher(message);
                    if (compile.lookingAt()) {
                        bump(counts, "tiered_compiles");
                        if (compile.group(1).equals("4")) {
                            bump(counts, "c2_compiles");
                            if (target.matcher(compile.group(2)).find()) {
                                bump(counts, "c2_target");
                            }
                            Matcher site = IC_SITE.matcher(compile.group(2));
                            if (site.find()) {
                                icSites.add(site.group(1));
                            }
                        }
                    }
                } else if (tags.contains("[deoptimization")) {
                    if (message.contains("trap_bci=")) {
                        bump(counts, "deopts");
                    }
                } else if (tags.contains("[exceptions")) {
                    if (message.startsWith("Exception <a 'java/lang/NullPointerException'")) {
                        bump(counts, "npe_created");
                    }
                    if (message.contains("thrown in C1 compiled method")
                            || message.contains("thrown in C2 compiled method")
                            || EXCEPTION_AT.matcher(message).lookingAt()) {
                        bump(counts, "compiled_exceptions");
                    }
                    if (message.contains("NullPointerException") && message.contains("'icsite'")
                            && message.contains("[Exception ()")) {
                        bump(counts, "npe_through_icsite");
                    }
                } else if (tags.contains("[class,unload")) {
                    bump(counts, "class_unloads");
                }
            }
        }
        counts.put("c2_icsites", (long) icSites.size());
        // JitStress reports these two itself; they are not in the log.
        counts.put("execution_samples", stat(stdout, "executionSamples"));
        counts.put("redefinitions", stat(stdout, "redefinitions"));
        return counts;
    }

    private static void bump(Map<String, Long> counts, String key) {
        counts.merge(key, 1L, Long::sum);
    }

    private static long stat(String stdout, String key) {
        Matcher matcher = Pattern.compile(key + "=(\\d+)").matcher(stdout);
        return matcher.find() ? Long.parseLong(matcher.group(1)) : 0;
    }

    private Driver() {}
}
