// Run with `node scripts/test_theme_studios.cjs`. Exercises the actual load
// handler and rendered styles; this DOM stub does not verify browser layout.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const root = path.resolve(__dirname, '..');
const backgrounds = JSON.parse(fs.readFileSync(path.join(root, 'pluto-tui/theme-backgrounds.json'), 'utf8'));
const script = name => fs.readFileSync(path.join(root, 'docs', name), 'utf8').match(/<script>([\s\S]*?)<\/script>/)[1];
const elements = new Map();
function element(id) {
  if (!elements.has(id)) elements.set(id, {
    value: '', checked: false, style: {}, handlers: {},
    classList: { add() {}, remove() {} },
    querySelectorAll: () => [],
    addEventListener(type, handler) { this.handlers[type] = handler; },
  });
  return elements.get(id);
}
const context = vm.createContext({ document: {
  getElementById: element, querySelector: element, querySelectorAll: () => [],
} });
vm.runInContext(script('pluto-statusline-studio.html'), context);
assert.equal(element('term').style.background, backgrounds['Catppuccin Mocha']);
for (const file of fs.readdirSync(path.join(root, 'pluto-tui/themes'))) {
  const palette = JSON.parse(fs.readFileSync(path.join(root, 'pluto-tui/themes', file), 'utf8'));
  element('bundled').value = file.replace(/\.json$/, '');
  element('loadBundled').handlers.click();
  assert.equal(element('term').style.background, backgrounds[palette.name], palette.name);
  assert.ok(element('termBody').innerHTML.includes(palette.colors.prompt), palette.name);
}
element('pvBg').checked = true;
element('pvBg').handlers.change();
assert.equal(element('term').style.background, '#f2f0e8');
element('reset').handlers.click();
assert.equal(element('term').style.background, backgrounds['Catppuccin Mocha']);
assert.equal(element('pvBg').checked, false);

// The palette selection function supplies the editable terminal color in the
// theme studio. Skip DOM initialization; execute the shipped function itself.
const themeContext = vm.createContext({});
const themeScript = script('pluto-theme-studio.html').replace(/    renderPresetOptions\(\);\s*loadState\(\);\s*bindEvents\(\);\s*renderAll\(\);\s*$/, '');
vm.runInContext(themeScript, themeContext);
for (const [name, background] of Object.entries(backgrounds)) {
  assert.equal(vm.runInContext(`paletteColors(${JSON.stringify(name)}).terminal`, themeContext), background, name);
}
console.log('Both studios use every bundled reference background; statusline load, override, and reset pass.');
