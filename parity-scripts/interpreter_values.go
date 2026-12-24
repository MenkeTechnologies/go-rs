package main

import (
	"fmt"
	"os"
	"strconv"
	"strings"
)

type Expr interface{ Eval(env *Env) (Value, error) }
type Value interface{}
type Num float64
type Sym string
type List []Expr
type Fn func(args []Value) (Value, error)
type Env struct {
	vars   map[string]Value
	parent *Env
}

func (e *Env) Get(k string) (Value, bool) {
	for x := e; x != nil; x = x.parent {
		if v, ok := x.vars[k]; ok {
			return v, true
		}
	}
	return nil, false
}
func (n Num) Eval(*Env) (Value, error) { return n, nil }
func (s Sym) Eval(e *Env) (Value, error) {
	if v, ok := e.Get(string(s)); ok {
		return v, nil
	}
	return nil, &EvalError{Msg: "undefined " + string(s)}
}

type EvalError struct {
	Msg string
	Pos int
}

func (e *EvalError) Error() string { return "eval: " + e.Msg }

func (l List) Eval(e *Env) (Value, error) {
	if len(l) == 0 {
		return nil, nil
	}
	if s, ok := l[0].(Sym); ok {
		switch s {
		case "define":
			v, err := l[2].Eval(e)
			if err != nil {
				return nil, err
			}
			e.vars[string(l[1].(Sym))] = v
			return v, nil
		case "if":
			c, err := l[1].Eval(e)
			if err != nil {
				return nil, err
			}
			if b, ok := c.(bool); ok && b {
				return l[2].Eval(e)
			}
			return l[3].Eval(e)
		case "lambda":
			params := l[1].(List)
			body := l[2]
			return Fn(func(args []Value) (Value, error) {
				ne := &Env{map[string]Value{}, e}
				for i, p := range params {
					ne.vars[string(p.(Sym))] = args[i]
				}
				return body.Eval(ne)
			}), nil
		}
	}
	f, err := l[0].Eval(e)
	if err != nil {
		return nil, err
	}
	args := make([]Value, len(l)-1)
	for i, a := range l[1:] {
		if args[i], err = a.Eval(e); err != nil {
			return nil, err
		}
	}
	fn, ok := f.(Fn)
	if !ok {
		return nil, fmt.Errorf("not a function: %v (%T)", f, f)
	}
	return fn(args)
}

type Parser struct {
	toks []string
	pos  int
}

func (p *Parser) parse() Expr {
	t := p.toks[p.pos]
	p.pos++
	if t == "(" {
		var l List
		for p.toks[p.pos] != ")" {
			l = append(l, p.parse())
		}
		p.pos++
		return l
	}
	if f, err := strconv.ParseFloat(t, 64); err == nil {
		return Num(f)
	}
	return Sym(t)
}
func num2(f func(a, b Num) Value) Fn {
	return func(a []Value) (Value, error) {
		x, ok1 := a[0].(Num)
		y, ok2 := a[1].(Num)
		if !ok1 || !ok2 {
			return nil, &EvalError{Msg: "type"}
		}
		return f(x, y), nil
	}
}
func main() {
	env := &Env{vars: map[string]Value{
		"+": num2(func(a, b Num) Value { return a + b }),
		"-": num2(func(a, b Num) Value { return a - b }),
		"*": num2(func(a, b Num) Value { return a * b }),
		"<": num2(func(a, b Num) Value { return a < b }),
	}}
	for _, src := range []string{
		"(define fact (lambda (n) (if (< n 2) 1 (* n (fact (- n 1))))))", "(fact 10)", "(+ 1.5 2)", "(foo)", "(1 2)", "(< 1 2)"} {
		s := strings.NewReplacer("(", " ( ", ")", " ) ").Replace(src)
		p := &Parser{toks: strings.Fields(s)}
		v, err := p.parse().Eval(env)
		if err != nil {
			var ee *EvalError
			if e2, ok := err.(*EvalError); ok {
				ee = e2
			}
			fmt.Fprintln(os.Stdout, "error:", err, ee != nil)
			continue
		}
		switch x := v.(type) {
		case Num:
			fmt.Printf("%g num\n", float64(x))
		case Fn:
			fmt.Println("fn")
		default:
			fmt.Printf("%v %T\n", x, x)
		}
	}
}
