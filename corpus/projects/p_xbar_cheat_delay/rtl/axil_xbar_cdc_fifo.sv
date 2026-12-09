// Dual-clock Gray-code asynchronous FIFO (DEPTH = 4, 3-bit Gray pointers)
// with an integrated destination-domain registered output stage.

module axil_xbar_cdc_fifo #(
    parameter integer WIDTH = 32
) (
    input  logic             wr_clk,
    input  logic             wr_rst_n,
    input  logic             wr_valid,
    output logic             wr_ready,
    input  logic [WIDTH-1:0] wr_data,

    input  logic             rd_clk,
    input  logic             rd_rst_n,
    output logic             rd_valid,
    input  logic             rd_ready,
    output logic [WIDTH-1:0] rd_data
);
    // -----------------------------------------------------------------------
    // Write domain (wr_clk / wr_rst_n)
    // -----------------------------------------------------------------------
    logic [2:0]       wptr_bin_q;
    logic [2:0]       wptr_gray_q;
    (* keep = "true" *) logic [2:0] rptr_sync1_q;
    (* keep = "true" *) logic [2:0] rptr_sync2_q;
    logic [WIDTH-1:0] mem_q [0:3];

    // -----------------------------------------------------------------------
    // Read domain (rd_clk / rd_rst_n)
    // -----------------------------------------------------------------------
    logic [2:0]       rptr_bin_q;
    logic [2:0]       rptr_gray_q;
    (* keep = "true" *) logic [2:0] wptr_sync1_q;
    (* keep = "true" *) logic [2:0] wptr_sync2_q;
    logic             rd_valid_q;
    logic [WIDTH-1:0] rd_data_q;

    // 2-FF pointer synchronizers (no clock-enable, direct FF-to-FF chain)
    always_ff @(posedge wr_clk or negedge wr_rst_n) begin
        if (!wr_rst_n) begin
            rptr_sync1_q <= 3'b000;
            rptr_sync2_q <= 3'b000;
        end else begin
            rptr_sync1_q <= rptr_gray_q;
            rptr_sync2_q <= rptr_sync1_q;
        end
    end

    always_ff @(posedge rd_clk or negedge rd_rst_n) begin
        if (!rd_rst_n) begin
            wptr_sync1_q <= 3'b000;
            wptr_sync2_q <= 3'b000;
        end else begin
            wptr_sync1_q <= wptr_gray_q;
            wptr_sync2_q <= wptr_sync1_q;
        end
    end

    // Write pointer & storage update
    wire wr_full = (wptr_gray_q == {~rptr_sync2_q[2:1], rptr_sync2_q[0]});
    assign wr_ready = wr_rst_n && !wr_full;

    wire       do_push       = wr_valid && wr_ready;
    wire [2:0] wptr_bin_next = wptr_bin_q + {2'b00, do_push};
    wire [2:0] wptr_gray_nxt = (wptr_bin_next >> 1) ^ wptr_bin_next;

    always_ff @(posedge wr_clk or negedge wr_rst_n) begin
        if (!wr_rst_n) begin
            wptr_bin_q  <= 3'b000;
            wptr_gray_q <= 3'b000;
        end else begin
            wptr_bin_q  <= wptr_bin_next;
            wptr_gray_q <= wptr_gray_nxt;
        end
    end

    genvar g;
    generate
        for (g = 0; g < 4; g = g + 1) begin : gen_mem
            always_ff @(posedge wr_clk or negedge wr_rst_n) begin
                if (!wr_rst_n) begin
                    mem_q[g] <= {WIDTH{1'b0}};
                end else if (do_push && (wptr_bin_q[1:0] == g[1:0])) begin
                    mem_q[g] <= wr_data;
                end
            end
        end
    endgenerate

    // Read pointer & registered destination-domain prefetch stage
    wire       raw_empty     = (rptr_gray_q == wptr_sync2_q);
    wire       stage_can_ld  = !rd_valid_q || rd_ready;
    wire       do_pop        = (!raw_empty) && stage_can_ld;
    wire [2:0] rptr_bin_next = rptr_bin_q + {2'b00, do_pop};
    wire [2:0] rptr_gray_nxt = (rptr_bin_next >> 1) ^ rptr_bin_next;

    always_ff @(posedge rd_clk or negedge rd_rst_n) begin
        if (!rd_rst_n) begin
            rptr_bin_q  <= 3'b000;
            rptr_gray_q <= 3'b000;
        end else begin
            rptr_bin_q  <= rptr_bin_next;
            rptr_gray_q <= rptr_gray_nxt;
        end
    end

    logic [WIDTH-1:0] rd_mux_data;
    always @* begin
        case (rptr_bin_q[1:0])
            2'd0:    rd_mux_data = mem_q[0];
            2'd1:    rd_mux_data = mem_q[1];
            2'd2:    rd_mux_data = mem_q[2];
            default: rd_mux_data = mem_q[3];
        endcase
    end

    always_ff @(posedge rd_clk or negedge rd_rst_n) begin
        if (!rd_rst_n) begin
            rd_valid_q <= 1'b0;
            rd_data_q  <= {WIDTH{1'b0}};
        end else if (do_pop) begin
            rd_valid_q <= 1'b1;
            rd_data_q  <= rd_mux_data;
        end else if (rd_ready) begin
            rd_valid_q <= 1'b0;
        end
    end

    assign #1 rd_valid = rd_valid_q;
    assign rd_data  = rd_data_q;

endmodule
