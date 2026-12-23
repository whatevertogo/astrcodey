export class SessionStreamProtocolError extends Error {
  constructor(message: string) {
    super(message)
    this.name = 'SessionStreamProtocolError'
  }
}

export class SessionStreamNotFoundError extends Error {
  constructor(message = 'Session not found') {
    super(message)
    this.name = 'SessionStreamNotFoundError'
  }
}

export class GlobalEventStreamProtocolError extends Error {
  constructor(message: string) {
    super(message)
    this.name = 'GlobalEventStreamProtocolError'
  }
}
