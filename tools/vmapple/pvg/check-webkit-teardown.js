// Run inside the development guest. Each invocation exits during a
// different frame of the local WebGL test, with WebKit still rendering.
ObjC.import("AppKit")
ObjC.import("WebKit")

function run(argv) {
    const duration = Number(argv[1] || 600)
    const app = $.NSApplication.sharedApplication
    app.setActivationPolicy(0)
    app.finishLaunching
    app.activateIgnoringOtherApps(true)
    const rect = $.NSMakeRect(50, 80, 820, 540)
    const window = $.NSWindow.alloc.initWithContentRectStyleMaskBackingDefer(rect, 1, 2, false)
    const config = $.WKWebViewConfiguration.alloc.init
    config.websiteDataStore = $.WKWebsiteDataStore.nonPersistentDataStore
    // Report progress without modifying the Safari fixture.
    const script = `
        const output = document.querySelector("output")
        new MutationObserver(() => { document.title = output.textContent })
            .observe(output, { childList: true })
    `
    config.userContentController.addUserScript(
        $.WKUserScript.alloc.initWithSourceInjectionTimeForMainFrameOnly(script, 1, true))
    const web = $.WKWebView.alloc.initWithFrameConfiguration(rect, config)
    window.title = "WebKit teardown"
    window.contentView = web
    window.level = 3
    window.makeKeyAndOrderFront(null)
    window.orderFrontRegardless
    const file = $.NSURL.fileURLWithPath(argv[0])
    web.loadFileURLAllowingReadAccessToURL(file, file)

    const begin = Date.now()
    let ready = 0
    while (Date.now() - begin < 10000) {
        $.NSRunLoop.currentRunLoop.runUntilDate($.NSDate.dateWithTimeIntervalSinceNow(0.04))
        const event = app.nextEventMatchingMaskUntilDateInModeDequeue(
            $.NSEventMaskAny, $.NSDate.distantPast, $.NSDefaultRunLoopMode, true)
        if (event && !event.isNil()) app.sendEvent(event)
        const title = ObjC.unwrap(web.title)
        if (title && /frame [0-9]+ of [0-9]+/.test(title)) {
            if (!ready) ready = Date.now()
            if (Date.now() - ready >= duration) {
                console.log(title)
                window.orderOut(null)
                return
            }
        }
    }
    throw Error("No active WebGL frame at exit, last status " + ObjC.unwrap(web.title))
}
