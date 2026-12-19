// Offline plain-peer reproduction: no MSB roles, wallets, stores or public bootstrap.
const assert = require('node:assert/strict')
const { once } = require('node:events')
const DHT = require('hyperdht')
const UDX = require('udx-native')
const host = '127.0.0.1'
const common = { host, nodes: [] }

// bootstrapper() needs its port up front. Give it the same socket the OS assigned that port to.
class BootstrapUDX extends UDX {
  constructor() {
    super()
    this.bootstrapSocket = super.createSocket()
    this.bootstrapSocket.bind(0, host)
  }

  createSocket(opts) {
    if (!this.bootstrapSocket) return super.createSocket(opts)
    const socket = this.bootstrapSocket
    this.bootstrapSocket = null
    return socket
  }
}

const nodes = []
const timeout = setTimeout(() => { console.error('REPRO TIMEOUT'); process.exit(2) }, 20000)
;(async () => {
  const udx = new BootstrapUDX()
  const relay = DHT.bootstrapper(udx.bootstrapSocket.address().port, host, { ...common, udx })
  nodes.push(relay)
  await relay.fullyBootstrapped()
  const bootstrap = [{ host, port: relay.address().port }]
  for (let i = 0; i < 2; i++) {
    // An empty port range lets the OS choose. HyperDHT treats numeric zero as its default port.
    const node = new DHT({ ...common, port: [0, 0], bootstrap, ephemeral: true, firewalled: true })
    nodes.push(node)
    await node.fullyBootstrapped()
  }
  for (const node of nodes) assert.equal(node.address().host, host)
  const [, serverNode, client] = nodes
  const server = serverNode.createServer({ shareLocalAddress: true }, socket => {
    socket.on('error', () => {})
    socket.end('plain-peer-ok')
  })
  await server.listen(DHT.keyPair())
  console.log('local relay and two plain non-validator peers ready')
  const socket = client.connect(server.publicKey, { localConnection: true })
  let received = ''
  socket.on('data', b => { received += b })
  await once(socket, 'end')
  assert.equal(received, 'plain-peer-ok')
  socket.destroy()
  await server.close()
  for (const node of nodes.reverse()) await node.destroy()
  clearTimeout(timeout)
  console.log('PASS: encrypted plain-peer transfer through same-host relayed connection')
})().catch(err => { console.error(err.stack); process.exit(1) })
