#!/usr/bin/env node
// From the asset kit root, run node tools/apple.cjs to regenerate the catalog.
// Rendering requires librsvg and ImageMagick 7.
'use strict';
const fs = require('node:fs');
const path = require('node:path');
const assert = require('node:assert/strict');
const { execFileSync } = require('node:child_process');

const root = process.cwd();
const source = name => fs.readFileSync(path.join(root, 'vectors', 'finch-' + name + '.svg'), 'utf8');
const tile = source('tile');
const mark = source('mark');
const logo = [source('horizontal-navy'), source('horizontal-white')];
const output = path.join(root, 'apple');
const catalog = path.join(output, 'Finch.xcassets');

function folder(parent, name) {
  const directory = path.join(parent, name);
  fs.mkdirSync(directory, { recursive: true });
  return directory;
}

function manifest(directory, data) {
  const filename = path.join(directory, 'Contents.json');
  const contents = { ...data, info: { author: 'xcode', version: 1 } };
  fs.writeFileSync(filename, JSON.stringify(contents, null, 2) + '\n');
  const saved = JSON.parse(fs.readFileSync(filename, 'utf8'));
  const filenames = new Set();
  for (const image of saved.images || []) {
    assert(!filenames.has(image.filename), image.filename);
    assert(fs.statSync(path.join(directory, image.filename)).size > 0);
    filenames.add(image.filename);
  }
}

// Work at higher resolution so fine edges hold up in the small raster sizes.
function rasterize(svg, width, height, filename, opaque = false) {
  const zoom = width <= 256 ? 8 : width <= 720 ? 4 : 2;
  const pixels = execFileSync('rsvg-convert', ['--width', String(width * zoom),
    '--height', String(height * zoom)], { input: svg, maxBuffer: 32 * 1024 * 1024 });
  const args = ['png:-', '-filter', 'Box', '-resize', width + 'x' + height + '!',
    '-depth', '8', '-strip', '-define', 'png:exclude-chunk=date,time'];
  if (opaque) args.push('-background', '#11182a', '-alpha', 'remove', '-alpha', 'off');
  args.push((opaque ? 'PNG24:' : 'PNG32:') + filename);
  execFileSync('magick', args, { input: pixels });
  const header = fs.readFileSync(filename).subarray(0, 26);
  assert.equal(header.toString('ascii', 1, 4), 'PNG');
  assert.equal(header.readUInt32BE(16), width, filename);
  assert.equal(header.readUInt32BE(20), height, filename);
  assert.equal(header[24], 8, filename);
  assert.equal(header[25], opaque ? 2 : 6, filename);
}

// The Mac silhouette has continuous corners and extra breathing room at large sizes.
function macArtwork(size) {
  const box = size <= 32 ? 896 : 824;
  const inset = (1024 - box) / 2;
  const art = size === 16 ? 980 : size === 32 ? 916 : size === 64 ? 864 : 824;
  const origin = (1024 - art) / 2;
  const frame = 'M360 100H664 C741 100 763 101 798 111 C853 127 897 171 913 226 ' +
    'C923 261 924 283 924 360 V664 C924 741 923 763 913 798 C897 853 853 897 798 913 ' +
    'C763 923 741 924 664 924 H360 C283 924 261 923 226 913 C171 897 127 853 111 798 ' +
    'C101 763 100 741 100 664 V360 C100 283 101 261 111 226 C127 171 171 127 226 111 ' +
    'C261 101 283 100 360 100 Z';
  const viewBox = tile.match(/<svg\b[^>]*\bviewBox=["']([^"']+)/)[1];
  const artwork = tile.slice(tile.indexOf('>', tile.indexOf('<svg')) + 1, tile.lastIndexOf('</svg>'));
  return `<svg xmlns="http://www.w3.org/2000/svg" width="1024" height="1024" viewBox="0 0 1024 1024">
    <defs><clipPath id="mac-frame"><path d="${frame}"/></clipPath></defs>
    <g transform="translate(${inset} ${inset}) scale(${box / 824}) translate(-100 -100)">
      <g clip-path="url(#mac-frame)">
        <svg x="${origin}" y="${origin}" width="${art}" height="${art}" viewBox="${viewBox}">${artwork}</svg>
      </g>
    </g>
  </svg>`;
}

// An ICNS is a sequence of length-prefixed entries. Modern macOS reads PNG
// data directly, preserving the full alpha channel at every scale.
function chunk(code, bytes) {
  const header = Buffer.alloc(8);
  header.write(code, 0, 4, 'ascii');
  header.writeUInt32BE(8 + bytes.length, 4);
  return Buffer.concat([header, bytes]);
}

function createAppIcon() {
  const entryIDs = ['icp4', 'ic11', 'icp5', 'ic12', 'ic07', 'ic13', 'ic08', 'ic14', 'ic09', 'ic10'];
  const entries = [];
  const directory = folder(catalog, 'AppIcon.appiconset');
  const filename = 'Finch-iOS-1024.png';
  const images = [{ filename, idiom: 'universal', platform: 'ios', size: '1024x1024' }];
  rasterize(tile, 1024, 1024, path.join(directory, filename), true);
  for (const points of [16, 32, 128, 256, 512]) {
    for (const scale of [1, 2]) {
      const size = points + 'x' + points;
      const filename = 'icon_' + size + (scale === 2 ? '@2x' : '') + '.png';
      const pixels = points * scale;
      const file = path.join(directory, filename);
      rasterize(macArtwork(pixels), pixels, pixels, file);
      entries.push(chunk(entryIDs[entries.length], fs.readFileSync(file)));
      images.push({ filename, idiom: 'mac', scale: scale + 'x', size });
    }
  }
  manifest(directory, { images });
  assert.equal(entries.length, entryIDs.length);
  const icns = chunk('icns', Buffer.concat(entries));
  fs.writeFileSync(path.join(output, 'Finch.icns'), icns);
}

function imageSet(name, variants, width, height) {
  const directory = folder(catalog, name + '.imageset');
  const images = [];
  for (const [index, svg] of variants.entries()) {
    for (const scale of [1, 2, 3]) {
      const filename = name + (index ? '-dark' : '') + (scale > 1 ? '@' + scale + 'x' : '') + '.png';
      rasterize(svg, width * scale, height * scale, path.join(directory, filename));
      const image = { filename, idiom: 'universal', scale: scale + 'x' };
      if (index) image.appearances = [{ appearance: 'luminosity', value: 'dark' }];
      images.push(image);
    }
  }
  manifest(directory, { images, properties: { 'template-rendering-intent': 'original' } });
}

function build() {
  folder(output, 'Finch.xcassets');
  manifest(catalog, {});
  createAppIcon();
  imageSet('FinchMark', [mark], 64, 64);
  imageSet('FinchLogo', logo, 240, 80);
  const navy = { 'color-space': 'srgb', components: {
    alpha: '1.000', red: '0x11', green: '0x18', blue: '0x2A'
  } };
  manifest(folder(catalog, 'FinchNavy.colorset'), { colors: [{ idiom: 'universal', color: navy }] });
  console.log('Wrote apple/Finch.xcassets and apple/Finch.icns');
}

build();
