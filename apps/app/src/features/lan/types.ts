export interface LanDevice { id: string; name: string; protocol: number; code: string }
export interface LanPeer { id: string; name: string; address: string }
export interface LanOffer { sender: string; kind: 'text' | 'file'; name: string; size: number }
export interface LanRecord {
  id: string; direction: 'send' | 'receive'; peer: string; peerId?: string; kind: 'text' | 'file'; name: string;
  size: number; transferred: number; status: 'queued' | 'waiting' | 'transferring' | 'completed' | 'failed' | 'cancelled' | 'rejected' | 'expired';
  createdAt: number; path?: string; text?: string; error?: string;
}
export interface LanSnapshot {
  running: boolean; device?: LanDevice; addresses: string[]; peers: LanPeer[];
  incoming: { id: string; offer: LanOffer; address: string }[]; records: LanRecord[]; cancellable: string[]; historyRevision: number; discoveryError?: string;
}
export interface LanConnection { connectionId: string; device: LanDevice }
export interface LanHistoryDevice { key: string; id: string | null; name: string; latestAt: number; unread: number; latestUnreadId: string | null }
export interface LanHistoryPage { records: LanRecord[]; nextCursor: number | null }
