// Input port p (port_clk[p] domain): XY route decode on HEAD/SINGLE, per-VC
// wormhole route memory, crosspoint FIFO write steering, internal drain of
// illegal / U-turn packets and toggle-credit return to the upstream sender.
//
// Crosspoint bus index (j, v) -> j*2 + v; entries with j == PORT_ID are unused.

module rtr_in_port #(
    parameter integer PORT_ID    = 0,
    parameter integer FLIT_W     = 32,
    parameter integer GRID_X     = 4,
    parameter integer GRID_Y     = 4,
    parameter integer LOCAL_X    = 1,
    parameter integer LOCAL_Y    = 1,
    parameter integer VC_CREDITS = 4
) (
    input  logic                                   clk,
    input  logic                                   rst_n,

    input  logic                                   in_valid,
    input  logic                                   in_vc,
    input  logic [1:0]                             in_type,
    input  logic [FLIT_W-1:0]                      in_flit,
    output logic [1:0]                             credit_toggle,

    output logic [9:0]                             xp_wen,
    output logic [FLIT_W+1:0]                      xp_wdata,
    input  logic [10*($clog2(VC_CREDITS)+1)-1:0]   xp_occ
);
    localparam integer PW = $clog2(VC_CREDITS) + 1;
    localparam integer SW = PW + 3;

    localparam logic [1:0] T_HEAD   = 2'b00;
    localparam logic [1:0] T_SINGLE = 2'b11;

    localparam logic [4:0] GX  = GRID_X[4:0];
    localparam logic [4:0] GY  = GRID_Y[4:0];
    localparam logic [4:0] LX  = LOCAL_X[4:0];
    localparam logic [4:0] LY  = LOCAL_Y[4:0];
    localparam logic [2:0] PID = PORT_ID[2:0];

    // ------------------------------------------------------- route decode
    wire [4:0] dest_x = {1'b0, in_flit[3:0]};
    wire [4:0] dest_y = {1'b0, in_flit[7:4]};

    logic [2:0] xy_port;
    always_comb begin
        if (dest_x > LX) begin
            xy_port = 3'd1;
        end else if (dest_x < LX) begin
            xy_port = 3'd3;
        end else if (dest_y > LY) begin
            xy_port = 3'd0;
        end else if (dest_y < LY) begin
            xy_port = 3'd2;
        end else begin
            xy_port = 3'd4;
        end
    end

    wire hdr_legal = (dest_x < GX) && (dest_y < GY);
    wire hdr_drop  = !hdr_legal || (xy_port == PID);
    wire is_hdr    = (in_type == T_HEAD) || (in_type == T_SINGLE);

    logic [1:0][2:0] rt_port_q;
    logic [1:0]      rt_drop_q;

    always_ff @(posedge clk or negedge rst_n) begin
        if (!rst_n) begin
            rt_port_q <= '0;
            rt_drop_q <= 2'b11;
        end else if (in_valid && (in_type == T_HEAD)) begin
            rt_port_q[in_vc] <= xy_port;
            rt_drop_q[in_vc] <= hdr_drop;
        end
    end

    wire [2:0] cur_port = is_hdr ? xy_port  : rt_port_q[in_vc];
    wire       cur_drop = is_hdr ? hdr_drop : rt_drop_q[in_vc];

    genvar j, v;
    generate
        for (j = 0; j < 5; j = j + 1) begin : gen_wen_j
            for (v = 0; v < 2; v = v + 1) begin : gen_wen_v
                if (j == PORT_ID) begin : g_self
                    assign xp_wen[j*2+v] = 1'b0;
                end else begin : g_xp
                    assign xp_wen[j*2+v] = in_valid && (in_vc == v) && !cur_drop && (cur_port == j);
                end
            end
        end
    endgenerate

    assign xp_wdata = {in_flit, in_type};

    // ------------------------------------------------------- credit return
    // outst_q: flits accepted from upstream whose credit has not been returned.
    // held:    flits still occupying crosspoint FIFO slots (writer view).
    // A credit is owed whenever outst_q > held; one toggle per cycle per VC.
    logic [1:0] tog;

    generate
        for (v = 0; v < 2; v = v + 1) begin : gen_cr
            logic [PW-1:0] outst_q;
            logic          tog_q;

            wire [SW-1:0] held =
                {3'b000, xp_occ[(0*2+v)*PW +: PW]} + {3'b000, xp_occ[(1*2+v)*PW +: PW]} +
                {3'b000, xp_occ[(2*2+v)*PW +: PW]} + {3'b000, xp_occ[(3*2+v)*PW +: PW]} +
                {3'b000, xp_occ[(4*2+v)*PW +: PW]};
            wire acc  = in_valid && (in_vc == v);
            wire give = ({3'b000, outst_q} >= held);

            always_ff @(posedge clk or negedge rst_n) begin
                if (!rst_n) begin
                    outst_q <= '0;
                    tog_q   <= 1'b0;
                end else begin
                    outst_q <= outst_q + {{(PW-1){1'b0}}, acc} - {{(PW-1){1'b0}}, give};
                    tog_q   <= tog_q ^ give;
                end
            end

            assign tog[v] = tog_q;
        end
    endgenerate

    assign credit_toggle = tog;

endmodule
