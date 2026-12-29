// Adds this extension's frame to the page on the page's `stepcast-test-frame`
// event with detail 'add', and removes it with 'remove', as an agent's
// "working here" overlay comes and goes. The page answers with a
// `stepcast-test-frame-done` event once the frame has loaded, or is gone.
let frame = null;
window.addEventListener('stepcast-test-frame', (event) => {
  const done = (state) => window.dispatchEvent(new CustomEvent('stepcast-test-frame-done', { detail: state }));
  if (event.detail === 'add' && !frame) {
    frame = document.createElement('iframe');
    frame.src = chrome.runtime.getURL('frame.html');
    frame.style.cssText = 'position:fixed;right:0;bottom:0;width:160px;height:40px;border:0;z-index:2147483647';
    frame.addEventListener('load', () => done('added'), { once: true });
    document.documentElement.append(frame);
  } else if (event.detail === 'remove' && frame) {
    frame.remove();
    frame = null;
    done('removed');
  }
});
