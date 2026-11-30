// Command app prints a saturating sum and its embedded banner.
package main

import (
	_ "embed"
	"fmt"

	"example.com/samplemod/pkg/math"
)

//go:embed banner.txt
var banner string

func main() {
	fmt.Print(banner)
	fmt.Println(math.Describe("add", 2, 3), "=", math.Add(2, 3))
}
