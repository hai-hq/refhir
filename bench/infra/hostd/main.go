// hostd runs on each machine of a benchmark and tells the harness about it: the hardware, the clock
// offset, how ReFHIR was started, and the CPU and memory its processes have used.
//
//	hostd --listen 10.0.0.2:9180 --role server --process refhir --sqlite /data/refhir.sqlite
//
// It answers anyone who can reach it, with passwords and tokens removed. Bind it to the private
// network of the benchmark.
package main

import (
	"encoding/json"
	"flag"
	"log"
	"net/http"
	"strings"

	"github.com/hai-hq/refhir/bench/internal/host"
	"github.com/hai-hq/refhir/bench/internal/run"
)

func main() {
	listen := flag.String("listen", "127.0.0.1:9180", "address to serve on")
	role := flag.String("role", "", "server, replica, database or load")
	processes := flag.String("process", "", "names of the processes to report, separated by commas")
	sqlite := flag.String("sqlite", "", "SQLite database file to report on")
	flag.Parse()
	if *role == "" {
		log.Fatal("hostd: --role is needed")
	}
	names := strings.FieldsFunc(*processes, func(r rune) bool { return r == ',' })

	http.HandleFunc("GET /facts", func(w http.ResponseWriter, _ *http.Request) {
		facts := host.Facts{Machine: host.Machine(*role)}
		facts.Machine.ClockStart = host.ClockOffset()
		if p, ok := host.ByName("refhir"); ok {
			facts.Server = host.Server(p.PID)
		}
		if *sqlite != "" {
			facts.SQLite = host.SQLite(*sqlite)
		}
		reply(w, facts)
	})
	http.HandleFunc("GET /processes", func(w http.ResponseWriter, _ *http.Request) {
		out := map[string]run.Process{}
		for _, name := range names {
			if p, ok := host.ByName(name); ok {
				out[name] = p
			}
		}
		reply(w, out)
	})
	log.Printf("hostd: %s on %s", *role, *listen)
	log.Fatal(http.ListenAndServe(*listen, nil))
}

func reply(w http.ResponseWriter, value any) {
	w.Header().Set("Content-Type", "application/json")
	if err := json.NewEncoder(w).Encode(value); err != nil {
		log.Printf("hostd: %v", err)
	}
}
