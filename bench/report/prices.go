package main

import (
	"bufio"
	"fmt"
	"os"
	"strconv"
	"strings"

	"github.com/hai-hq/refhir/bench/internal/run"
)

// price is one row of bench/infra/prices.tsv.
type price struct {
	usd     float64
	checked string
}

// prices reads a price table, keyed by instance type and region.
func prices(path string) (map[[2]string]price, error) {
	file, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	defer file.Close()
	table := map[[2]string]price{}
	lines := bufio.NewScanner(file)
	for n := 1; lines.Scan(); n++ {
		line := lines.Text()
		if strings.TrimSpace(line) == "" || strings.HasPrefix(line, "#") {
			continue
		}
		fields := strings.Split(line, "\t")
		if len(fields) < 5 {
			return nil, fmt.Errorf("%s:%d: want 5 tab-separated columns, got %d", path, n, len(fields))
		}
		usd, err := strconv.ParseFloat(fields[2], 64)
		if err != nil || usd <= 0 {
			return nil, fmt.Errorf("%s:%d: the price %q is not a positive number", path, n, fields[2])
		}
		table[[2]string{fields[0], fields[1]}] = price{usd: usd, checked: fields[4]}
	}
	return table, lines.Err()
}

// addPrices fills the prices the run did not record. It changes no measured number.
func addPrices(r *run.Run, table map[[2]string]price) {
	for i := range r.Machines {
		m := &r.Machines[i]
		if p, ok := table[[2]string{m.Type, m.Region}]; ok && m.PricePerHour <= 0 {
			m.PricePerHour, m.PriceSource, m.PriceDate = p.usd, "added", p.checked
		}
	}
}

// priceNote says what a machine cost and where the price came from.
func priceNote(m run.Machine) string {
	if m.PricePerHour <= 0 {
		return "unknown"
	}
	from := map[string]string{
		"api":   "AWS Price List API, " + m.PriceDate,
		"table": "price table checked " + m.PriceDate,
		"added": "price table checked " + m.PriceDate + ", added after the run",
	}[m.PriceSource]
	if from == "" {
		from = "source not recorded"
	}
	return fmt.Sprintf("$%.4f an hour (%s)", m.PricePerHour, from)
}
