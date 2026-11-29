// Replaces the shell with an article of about 300 characters, as a client-side app would.
const sentence = 'Rendered paragraph produced by JavaScript after the page loaded in the browser. ';
document.getElementById('app').innerHTML =
  '<article><h1>Rendered article</h1><p>' + sentence.repeat(4) + '</p><p>' + sentence.repeat(2) + '</p></article>';
