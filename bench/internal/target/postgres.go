package target

import (
	"context"
	"fmt"
	"time"

	"github.com/jackc/pgx/v5"
)

func waitPostgres(ctx context.Context, url string) error {
	deadline := time.Now().Add(time.Minute)
	for {
		conn, err := pgx.Connect(ctx, url)
		if err == nil {
			// The image restarts the server once while it sets the database up.
			_, err = conn.Exec(ctx, "CREATE EXTENSION IF NOT EXISTS pg_stat_statements")
			conn.Close(ctx)
			if err == nil {
				time.Sleep(time.Second)
				if again, err := pgx.Connect(ctx, url); err == nil {
					again.Close(ctx)
					return nil
				}
			}
		}
		if time.Now().After(deadline) {
			return fmt.Errorf("Postgres was not ready: %w", err)
		}
		time.Sleep(200 * time.Millisecond)
	}
}

func postgresSettings(ctx context.Context, url string) (map[string]string, string, error) {
	conn, err := pgx.Connect(ctx, url)
	if err != nil {
		return nil, "", err
	}
	defer conn.Close(ctx)
	var version string
	if err := conn.QueryRow(ctx, "SHOW server_version").Scan(&version); err != nil {
		return nil, "", err
	}
	rows, err := conn.Query(ctx, "SELECT name, setting || COALESCE(' ' || unit, '') FROM pg_settings WHERE category <> 'Preset Options'")
	if err != nil {
		return nil, "", err
	}
	defer rows.Close()
	out := map[string]string{}
	for rows.Next() {
		var name, setting string
		if err := rows.Scan(&name, &setting); err != nil {
			return nil, "", err
		}
		out[name] = setting
	}
	return out, version, rows.Err()
}

func postgresBytes(ctx context.Context, url string) (int64, error) {
	conn, err := pgx.Connect(ctx, url)
	if err != nil {
		return 0, err
	}
	defer conn.Close(ctx)
	var size int64
	err = conn.QueryRow(ctx, "SELECT pg_database_size(current_database())").Scan(&size)
	return size, err
}

// postgresStats is one reading of the counters of pg_stat_database, and the totals of
// pg_stat_statements where that extension is installed.
func postgresStats(ctx context.Context, conn *pgx.Conn) map[string]float64 {
	out := map[string]float64{}
	add := func(query string) {
		rows, err := conn.Query(ctx, query)
		if err != nil {
			return
		}
		defer rows.Close()
		for rows.Next() {
			var name string
			var value float64
			if rows.Scan(&name, &value) == nil {
				out[name] = value
			}
		}
	}
	add(`SELECT e.key, e.value::float8 FROM pg_stat_database d,
		LATERAL jsonb_each_text(to_jsonb(d) - 'datid' - 'datname' - 'stats_reset' - 'checksum_failures' - 'checksum_last_failure') e
		WHERE d.datname = current_database() AND e.value IS NOT NULL`)
	add(`SELECT 'statements_calls', COALESCE(sum(calls), 0)::float8 FROM pg_stat_statements
		UNION ALL SELECT 'statements_exec_ms', COALESCE(sum(total_exec_time), 0)::float8 FROM pg_stat_statements
		UNION ALL SELECT 'statements_wal_bytes', COALESCE(sum(wal_bytes), 0)::float8 FROM pg_stat_statements`)
	return out
}
