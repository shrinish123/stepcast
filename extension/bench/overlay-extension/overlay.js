// A small frame of this extension in the corner of every page.
const frame = document.createElement('iframe');
frame.src = chrome.runtime.getURL('frame.html');
frame.style.cssText = 'position:fixed;right:0;bottom:0;width:120px;height:40px;border:0;z-index:2147483647';
document.documentElement.append(frame);
