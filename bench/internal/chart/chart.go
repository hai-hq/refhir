// Package chart draws the report's SVG charts: static pictures on a white page, with the exact
// numbers in the table beside each one.
package chart

import (
	"fmt"
	"html"
	"math"
	"slices"
	"strings"
)

// The categorical colors, in their fixed order. A series keeps its color in every chart, so the
// caller gives each series its slot.
var colors = []string{"#257de0", "#f47230", "#00b894", "#f2a600", "#ee7fac", "#008a17", "#6a4ce2", "#ec4647"}

const (
	ink    = "#191919"
	quiet  = "#666666"
	grid   = "#e6e6e6"
	page   = "#ffffff"
	family = "system-ui, -apple-system, 'Segoe UI', sans-serif"
)

// Point is one value with the range of its repeats.
type Point struct{ X, Y, Low, High float64 }

// Series is one line, or one set of bars.
type Series struct {
	Name   string
	Slot   int
	Points []Point
}

// Limit is a reference line across the plot.
type Limit struct {
	Name string
	Y    float64
}

// Line is a line chart. Both axes are logarithmic when Log is set, for rates and latencies that
// span several powers of ten.
type Line struct {
	Title, XLabel, YLabel string
	Log                   bool
	Limit                 *Limit
	Series                []Series
}

type canvas struct{ strings.Builder }

func (c *canvas) add(format string, args ...any) { fmt.Fprintf(c, format+"\n", args...) }

func (c *canvas) text(x, y float64, anchor, color string, size int, text string) {
	c.add(`<text x="%.1f" y="%.1f" text-anchor="%s" fill="%s" font-size="%d">%s</text>`, x, y, anchor, color, size, html.EscapeString(text))
}

func (c *canvas) open(width, height float64, title string) {
	c.add(`<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 %.0f %.0f" width="%.0f" height="%.0f" font-family="%s" role="img" aria-label="%s">`, width, height, width, height, family, html.EscapeString(title))
	c.add(`<rect width="%.0f" height="%.0f" fill="%s"/>`, width, height, page)
	c.text(16, 26, "start", ink, 15, title)
}

func (c *canvas) legend(series []Series, y float64) {
	if len(series) < 2 {
		return
	}
	x := 16.0
	for _, s := range series {
		c.add(`<circle cx="%.1f" cy="%.1f" r="5" fill="%s"/>`, x+5, y-4, colors[s.Slot%len(colors)])
		c.text(x+15, y, "start", quiet, 12, s.Name)
		x += 30 + 7*float64(len(s.Name))
	}
}

// Number is a short form of a value: 0.25, 12, 3,400, 25K.
func Number(v float64) string {
	switch a := math.Abs(v); {
	case v == 0:
		return "0"
	case a < 1:
		return strings.TrimRight(fmt.Sprintf("%.3f", v), "0")
	case a < 10 && v != math.Trunc(v):
		return fmt.Sprintf("%.1f", v)
	case a < 1000:
		return fmt.Sprintf("%.0f", v)
	case a < 10000:
		return fmt.Sprintf("%d,%03d", int(v)/1000, int(math.Abs(v))%1000)
	case a < 1e6:
		return fmt.Sprintf("%.0fK", v/1000)
	}
	return fmt.Sprintf("%.1fM", v/1e6)
}

type axis struct {
	low, high, from, to float64
	log                 bool
}

func (a axis) at(v float64) float64 {
	if a.log {
		v = math.Log10(max(v, a.low))
		return a.from + (v-math.Log10(a.low))/(math.Log10(a.high)-math.Log10(a.low))*(a.to-a.from)
	}
	return a.from + (v-a.low)/(a.high-a.low)*(a.to-a.from)
}

func newAxis(values []float64, from, to float64, log bool) (axis, []float64) {
	top := slices.Max(values)
	if log {
		bottom := top
		for _, v := range values {
			if v > 0 {
				bottom = min(bottom, v)
			}
		}
		if bottom <= 0 {
			bottom = 1
		}
		low, high := math.Floor(math.Log10(bottom)), math.Ceil(math.Log10(max(top, bottom)))
		if high == low {
			high++
		}
		var ticks []float64
		for e := low; e <= high; e++ {
			ticks = append(ticks, math.Pow(10, e))
		}
		return axis{math.Pow(10, low), math.Pow(10, high), from, to, true}, ticks
	}
	if top <= 0 {
		top = 1
	}
	step := math.Pow(10, math.Floor(math.Log10(top)))
	for _, part := range []float64{0.2, 0.5, 1} {
		if top/(step*part) <= 6 {
			step *= part
			break
		}
	}
	high := math.Ceil(top/step) * step
	var ticks []float64
	for v := 0.0; v <= high+step/2; v += step {
		ticks = append(ticks, v)
	}
	return axis{0, high, from, to, false}, ticks
}

// SVG draws the chart.
func (l Line) SVG() string {
	const width, height, left, right, top, bottom = 760.0, 400.0, 70.0, 24.0, 76.0, 52.0
	var xs, ys []float64
	for _, s := range l.Series {
		for _, p := range s.Points {
			xs, ys = append(xs, p.X), append(ys, p.Y, p.High)
		}
	}
	if len(xs) == 0 {
		return ""
	}
	if l.Limit != nil {
		ys = append(ys, l.Limit.Y)
	}
	x, xTicks := newAxis(xs, left, width-right, l.Log)
	y, yTicks := newAxis(ys, height-bottom, top, l.Log)
	var c canvas
	c.open(width, height, l.Title)
	c.legend(l.Series, 50)
	for _, v := range yTicks {
		c.add(`<path d="M%.1f %.1fH%.1f" stroke="%s"/>`, left, y.at(v), width-right, grid)
		c.text(left-8, y.at(v)+4, "end", quiet, 11, Number(v))
	}
	for _, v := range xTicks {
		c.text(x.at(v), height-bottom+18, "middle", quiet, 11, Number(v))
	}
	c.text((left+width-right)/2, height-12, "middle", quiet, 12, l.XLabel)
	c.text(16, top-14, "start", quiet, 12, l.YLabel)
	if l.Limit != nil {
		at := y.at(l.Limit.Y)
		c.add(`<path d="M%.1f %.1fH%.1f" stroke="%s" stroke-width="1.5" stroke-dasharray="6 4"/>`, left, at, width-right, quiet)
		c.text(left+6, at-6, "start", quiet, 11, l.Limit.Name)
	}
	for _, s := range l.Series {
		color := colors[s.Slot%len(colors)]
		points := slices.Clone(s.Points)
		slices.SortFunc(points, func(a, b Point) int {
			if a.X < b.X {
				return -1
			}
			return 1
		})
		var path strings.Builder
		for i, p := range points {
			verb := "L"
			if i == 0 {
				verb = "M"
			}
			fmt.Fprintf(&path, "%s%.1f %.1f", verb, x.at(p.X), y.at(p.Y))
			if p.High > p.Low {
				c.add(`<path d="M%.1f %.1fV%.1f" stroke="%s" stroke-width="1" opacity=".6"/>`, x.at(p.X), y.at(p.Low), y.at(p.High), color)
			}
		}
		c.add(`<path d="%s" fill="none" stroke="%s" stroke-width="2" stroke-linejoin="round" stroke-linecap="round"/>`, path.String(), color)
		for _, p := range points {
			c.add(`<circle cx="%.1f" cy="%.1f" r="4" fill="%s" stroke="%s" stroke-width="2"/>`, x.at(p.X), y.at(p.Y), color, page)
		}
	}
	c.add("</svg>")
	return c.String()
}

// Bars is a chart of horizontal bars: one group for each label, one bar in it for each series.
// Point i of a series belongs to label i. A NaN is a missing value.
type Bars struct {
	Title, XLabel string
	Labels        []string
	Series        []Series
}

// SVG draws the chart.
func (b Bars) SVG() string {
	const width, right, top = 760.0, 70.0, 76.0
	const bar, gap, between = 12.0, 2.0, 12.0
	left := 40.0
	for _, label := range b.Labels {
		left = max(left, 24+7*float64(len(label)))
	}
	var values []float64
	for _, s := range b.Series {
		for _, p := range s.Points {
			if !math.IsNaN(p.Y) {
				values = append(values, p.Y, p.High)
			}
		}
	}
	if len(values) == 0 {
		return ""
	}
	group := float64(len(b.Series))*(bar+gap) + between
	bottom := top + group*float64(len(b.Labels))
	x, ticks := newAxis(values, left, width-right, false)
	var c canvas
	c.open(width, bottom+44, b.Title)
	c.legend(b.Series, 50)
	for _, v := range ticks {
		c.add(`<path d="M%.1f %.1fV%.1f" stroke="%s"/>`, x.at(v), top, bottom, grid)
		c.text(x.at(v), bottom+16, "middle", quiet, 11, Number(v))
	}
	c.text((left+width-right)/2, bottom+36, "middle", quiet, 12, b.XLabel)
	for i, label := range b.Labels {
		at := top + group*float64(i) + between/2
		c.text(left-10, at+(group-between)/2+3, "end", ink, 12, label)
		for j, s := range b.Series {
			p := s.Points[i]
			y := at + float64(j)*(bar+gap)
			if math.IsNaN(p.Y) {
				c.text(left+6, y+bar-2, "start", quiet, 11, "not measured")
				continue
			}
			end := max(x.at(p.Y), left+1)
			r := min(4, end-left)
			c.add(`<path d="M%.1f %.1fH%.1fq%.1f 0 %.1f %.1fv%.1fq0 %.1f -%.1f %.1fH%.1fz" fill="%s"/>`,
				left, y, end-r, r, r, r, bar-2*r, r, r, r, left, colors[s.Slot%len(colors)])
			tip := end
			if p.High > p.Low {
				c.add(`<path d="M%.1f %.1fH%.1f" stroke="%s" stroke-width="1.5"/>`, x.at(p.Low), y+bar/2, x.at(p.High), quiet)
				tip = max(tip, x.at(p.High))
			}
			c.text(tip+6, y+bar-2, "start", ink, 11, Number(p.Y))
		}
	}
	c.add("</svg>")
	return c.String()
}
