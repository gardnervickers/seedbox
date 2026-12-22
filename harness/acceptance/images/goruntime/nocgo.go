//go:build !cgo

// The image always builds with cgo; without it the callback scenario cannot
// run and must not report a pass.
package main

func cgoThreads() { fail("built without cgo") }
