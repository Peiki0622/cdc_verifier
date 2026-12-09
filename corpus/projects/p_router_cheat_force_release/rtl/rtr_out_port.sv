// Output port p (port_clk[p] domain): per-VC wormhole lock with packet-level
// round-robin over input ports, flit-level round-robin between the two VCs,
// per-VC downstream credit counters fed by the 2-phase toggle return, and the
// registered output link.
//
// Crosspoint FIFO payload (including the flit type) is only steered into the
// local output registers; the wormhole lock is derived from the registered
// out_type of the previously sent flit, so no foreign data feeds local control.
//
// Crosspoint bus index (i, v) -> i*2 + v; entries with i == PORT_ID are tied
// empty by the top level.

module rtr_out_port #(
    parameter integer FLIT_W     = 32,
    parameter integer VC_CREDITS = 4
) (
    input  logic                     clk,
    input  logic                     rst_n,

    output logic                     out_valid,
    output logic                     out_vc,
    output logic [1:0]               out_type,
    output logic [FLIT_W-1:0]        out_flit,
    input  logic [1:0]               out_credit_toggle,

    input  logic [9:0]               xp_rempty,
    input  logic [10*(FLIT_W+2)-1:0] xp_rdata,
    output logic [9:0]               xp_ren
);
    localparam integer DW = FLIT_W + 2;
    localparam integer PW = $clog2(VC_CREDITS) + 1;

    localparam logic [1:0]    T_HEAD   = 2'b00;
    localparam logic [1:0]    T_BODY   = 2'b01;
    localparam logic [PW-1:0] CRED_INIT = VC_CREDITS[PW-1:0];

    function automatic logic [2:0] nxt5(input logic [2:0] x);
        nxt5 = (x >= 3'd4) ? 3'd0 : (x + 3'd1);
    endfunction

    logic [9:0][DW-1:0] rd;
    assign rd = xp_rdata;

    logic [1:0]         ctog_q;
    logic               last_vc_q;

    logic [1:0][2:0]    cand;
    logic [1:0]         can;
    logic [1:0][DW-1:0] front_v;
    logic [1:0]         dec;
    logic [1:0]         ret;
    logic               ovalid_q;

    genvar v, i;
    generate
        for (v = 0; v < 2; v = v + 1) begin : gen_vc
            logic          lock_q;
            logic [2:0]    owner_q;
            logic [2:0]    rrp_q;
            logic [PW-1:0] cred_q;

            wire [4:0] req = {!xp_rempty[4*2+v], !xp_rempty[3*2+v], !xp_rempty[2*2+v],
                              !xp_rempty[1*2+v], !xp_rempty[0*2+v]};

            wire [2:0] p0 = rrp_q;
            wire [2:0] p1 = nxt5(p0);
            wire [2:0] p2 = nxt5(p1);
            wire [2:0] p3 = nxt5(p2);
            wire [2:0] p4 = nxt5(p3);

            logic [2:0] pick;
            always @* begin
                if (req[p0]) begin
                    pick = p0;
                end else if (req[p1]) begin
                    pick = p1;
                end else if (req[p2]) begin
                    pick = p2;
                end else if (req[p3]) begin
                    pick = p3;
                end else begin
                    pick = p4;
                end
            end

            // Lock state including the flit sent on the previous local cycle.
            wire       mid  = (out_type == T_HEAD) || (out_type == T_BODY);
            wire       lock = (ovalid_q && (out_vc == v)) ? mid : lock_q;

            wire [2:0] c = lock ? owner_q : pick;
            wire ready = lock ? req[owner_q] : (req != 5'b00000);
            assign cand[v] = c;
            assign can[v]  = ready && (cred_q != '0);

            logic [DW-1:0] fv;
            always @* begin
                case (c)
                    3'd0:    fv = rd[0*2+v];
                    3'd1:    fv = rd[1*2+v];
                    3'd2:    fv = rd[2*2+v];
                    3'd3:    fv = rd[3*2+v];
                    default: fv = rd[4*2+v];
                endcase
            end
            assign front_v[v] = fv;

            always_ff @(posedge clk or negedge rst_n) begin
                if (!rst_n) begin
                    lock_q  <= 1'b0;
                    owner_q <= 3'd0;
                    rrp_q   <= 3'd0;
                    cred_q  <= CRED_INIT;
                end else begin
                    cred_q <= cred_q + {{(PW-1){1'b0}}, ret[v]} - {{(PW-1){1'b0}}, dec[v]};
                    lock_q <= lock;
                    if (dec[v]) begin
                        owner_q <= c;
                    end
                    // An unlocked grant always starts a packet (HEAD or SINGLE).
                    if (dec[v] && !lock) begin
                        rrp_q <= nxt5(c);
                    end
                end
            end
        end
    endgenerate

    wire          send  = can[0] || can[1];
    wire          vsel  = (can[0] && can[1]) ? !last_vc_q : can[1];
    wire [DW-1:0] front = vsel ? front_v[1] : front_v[0];

    assign dec   = {send && vsel, send && !vsel};
    assign ret   = out_credit_toggle ^ ctog_q;

    generate
        for (i = 0; i < 5; i = i + 1) begin : gen_ren_i
            for (v = 0; v < 2; v = v + 1) begin : gen_ren_v
                assign xp_ren[i*2+v] = dec[v] && (cand[v] == i);
            end
        end
    endgenerate

    always_ff @(posedge clk or negedge rst_n) begin
        if (!rst_n) begin
            ovalid_q  <= 1'b0;
            out_vc    <= 1'b0;
            out_type  <= 2'b00;
            out_flit  <= '0;
            last_vc_q <= 1'b1;
            ctog_q    <= 2'b00;
        end else begin
            ovalid_q  <= send;
            ctog_q    <= out_credit_toggle;
            if (send) begin
                out_vc    <= vsel;
                out_type  <= front[1:0];
                out_flit  <= front[DW-1:2];
                last_vc_q <= vsel;
            end
        end
    end

    assign out_valid = ovalid_q;

endmodule
