// go-work N: N iterations of JSON + regex + file I/O (measurement only).
//
// seedbox-bench fixture, imported from the container-bench campaign's gowork
// (vr P1b: -11 to -13 % in Colima; go-start-300 is 300 runs of `go-work 0`).
// Changes on import: the input files are generated in-process from a fixed
// seed instead of read from the cbench image (same shape: 3,000 records with
// a score, and 200 KB of source-like text), the work sits between the
// window markers of window.h, and the work line gives wall_ns and check.
package main

import (
	"encoding/json"
	"fmt"
	"os"
	"regexp"
	"strconv"
	"strings"
	"time"
)

func mark(name string) {
	f, err := os.OpenFile("/dev/seedbox/break", os.O_WRONLY, 0)
	if err != nil {
		return
	}
	f.Write([]byte(name))
	f.Close()
}

// The inputs, from a fixed linear congruential sequence.
func inputs(dir string) (string, string) {
	seed := uint32(12345)
	next := func(n uint32) uint32 { seed = seed*1103515245 + 12345; return (seed >> 8) % n }
	words := []string{"self", "value", "read_p", "used", "mode", "exact", "local", "return", "tuple", "print"}
	recs := make([]map[string]any, 3000)
	for i := range recs {
		tags := []string{}
		for k := uint32(0); k < next(5); k++ {
			tags = append(tags, words[next(10)])
		}
		recs[i] = map[string]any{"id": i, "name": words[next(10)], "score": next(100), "tags": tags,
			"active": next(2) == 1, "nested": map[string]any{"x": float64(next(1000)) / 1000, "y": int(next(2000)) - 1000}}
	}
	data, _ := json.Marshal(recs)
	var text strings.Builder
	for text.Len() < 200000 {
		fmt.Fprintf(&text, "    %s = %s(%s, %d)\n", words[next(10)], words[next(10)], words[next(10)], next(100))
	}
	os.MkdirAll(dir, 0o755)
	small, txt := dir+"/small.json", dir+"/text.txt"
	os.WriteFile(small, data, 0o644)
	os.WriteFile(txt, []byte(text.String()), 0o644)
	return small, txt
}

func main() {
	n, _ := strconv.Atoi(os.Args[1])
	// `go-work 0` is the start-up unit that exec-go and go-start-300 spawn:
	// no inputs and no markers (a child's marker would end its parent's window).
	small, txt := "", ""
	if n > 0 {
		small, txt = inputs("/tmp/cb/data")
	}
	re := regexp.MustCompile(`[A-Za-z_]+\(`)
	total := 0
	if n > 0 {
		mark("bench.start")
	}
	t0 := time.Now()
	for i := 0; i < n; i++ {
		b, _ := os.ReadFile(small)
		var recs []map[string]any
		if err := json.Unmarshal(b, &recs); err != nil {
			panic(err)
		}
		var out []map[string]any
		for _, r := range recs {
			if r["score"].(float64) > 50 {
				out = append(out, r)
			}
		}
		o, _ := json.Marshal(out)
		total += len(o)
		t, _ := os.ReadFile(txt)
		total += len(re.FindAllIndex(t[:200000], -1))
		os.MkdirAll("/tmp/cb/io", 0o755)
		buf := make([]byte, 4096)
		for k := 0; k < 50; k++ {
			p := fmt.Sprintf("/tmp/cb/io/f%d", k)
			os.WriteFile(p, buf, 0o644)
		}
		for k := 0; k < 50; k++ {
			p := fmt.Sprintf("/tmp/cb/io/f%d", k)
			d, _ := os.ReadFile(p)
			total += len(d)
			os.Remove(p)
		}
	}
	wall := time.Since(t0)
	if n > 0 {
		mark("bench.end")
	}
	fmt.Printf("go-work %d wall_ns=%d check=%d\n", n, wall.Nanoseconds(), total)
}
