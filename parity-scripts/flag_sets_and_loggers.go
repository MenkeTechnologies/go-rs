// `flag` sets, usage text and errors, a user `flag.Value`, and `log` loggers.
package main

import (
	"flag"
	"fmt"
	"log"
	"os"
	"strings"
	"time"
)

type list []string

func (l *list) String() string     { return strings.Join(*l, ",") }
func (l *list) Set(s string) error { *l = append(*l, s); return nil }

var verbose = flag.Bool("v", false, "verbose")

func main() {
	fs := flag.NewFlagSet("tool", flag.ContinueOnError)
	fs.SetOutput(os.Stdout)
	n := fs.Int("n", 5, "number of `things`")
	name := fs.String("name", "x", "the name")
	d := fs.Duration("wait", time.Second, "wait time")
	f := fs.Float64("f", 0, "ratio")
	var l list
	fs.Var(&l, "l", "list item")
	var b bool
	fs.BoolVar(&b, "b", false, "a bool")
	err := fs.Parse([]string{"-n", "7", "--name=bob", "-l", "a", "-l=b", "-b", "-wait", "1m30s", "rest", "-n"})
	fmt.Println(*n, *name, *d, *f, l, b, err, fs.Args(), fs.NArg(), fs.NFlag())
	fs.PrintDefaults()
	fmt.Println(fs.Parse([]string{"-n", "zz"}))
	fmt.Println(fs.Parse([]string{"-nope"}))
	fs.Visit(func(f *flag.Flag) { fmt.Print(f.Name, "=", f.Value, " ") })
	fmt.Println()
	flag.Parse()
	fmt.Println(*verbose, flag.NArg())

	lg := log.New(os.Stdout, "app: ", 0)
	lg.Println("hello", 3)
	lg.Printf("%d%%", 50)
	lg.SetPrefix("[x] ")
	lg.SetFlags(log.Lmsgprefix)
	lg.Print("a", 1, 2, "b")
	log.SetFlags(0)
	log.SetOutput(os.Stdout)
	log.Println("std")
	defer func() { fmt.Println("r:", recover()) }()
	log.Panicf("bad %d", 1)
}
