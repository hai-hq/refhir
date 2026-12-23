module github.com/hai-hq/refhir/bench

go 1.27

require (
	github.com/HdrHistogram/hdrhistogram-go v1.4.0
	github.com/coder/websocket v1.8.17
	github.com/hai-hq/refhir/clients/go v0.0.0-00010101000000-000000000000
	github.com/jackc/pgx/v5 v5.13.0
	golang.org/x/sync v0.22.0
	golang.org/x/text v0.41.0
)

require (
	github.com/jackc/pgpassfile v1.0.0 // indirect
	github.com/jackc/pgservicefile v0.0.0-20240606120523-5a60cdf6a761 // indirect
)

replace github.com/hai-hq/refhir/clients/go => ../clients/go
