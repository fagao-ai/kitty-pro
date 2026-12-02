//go:build easytier_native

package main

/*
#include "easytier_native.h"

// cgo cannot take the address of a //export function directly, and it skips
// preamble bodies in files that also //export. So the bridge and installer
// live here, in a preamble without exports; the declaration mirrors the
// generated export header (GoInt is int on every supported target).
extern void easyTierNativeLog(int level, char *message);
static void easyTierNativeLogBridge(int level, const char *message) {
	easyTierNativeLog(level, (char *)message);
}
void kitty_easytier_install_log(int max_level) {
	kitty_easytier_set_log(easyTierNativeLogBridge, max_level);
}
*/
import "C"
